// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 sachdevaethan5-prog
//
// Not part of agent-iphone 0.4.31. Added on 2026-12-24.

//! The live channel: the phone's picture for one window of the program that started this one, and the
//! owner's finger and keys from it.
//!
//! That program asks for it with `live/start` on standard input, which only exists with
//! `AGENT_IPHONE_LIVE=1`, and gets a port on 127.0.0.1 and a token for this one time. It isn't a tool,
//! so no list of tools ever shows it. It has nothing to do with approvals: it can't give one, ask for
//! one or see one, and it can't resume what was paused.
//!
//! The window's page opens a WebSocket. One page at a time, and only one with the token and from the
//! address that was named at the start.
//! - To the page: text messages that say how it's going (`video`, `over`, `locked`, `busy`), and binary
//!   ones, each a frame of HEVC (Annex B) behind [`HEAD`] bytes.
//! - From the page: what [`heard`] knows. Without `--allow-control` it's ignored.
//!
//! The owner always wins ([`Turns`]): a tool that would do something waits a moment while they use the
//! phone, and is then told no. One that only reads goes on.
//!
//! Nothing that's on the screen and nothing that's typed is written down or logged.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_iphone_core::{CoreError, PhoneClient};
use agent_iphone_protocol::hands::{Finger, Hands};
use agent_iphone_protocol::live::{STALL, screen_in};
use agent_iphone_protocol::{
    DarwinNotificationName, DarwinPushEvent, HardwareButton, KeyChord, LiveHevcFrame, LiveTap,
    MOD_LEFT_SHIFT, Orientation as Held, TIMING, ascii_char_to_hid, is_coredevice_error_9022,
    parse_key_combo,
};
use agent_iphone_vision::{Orientation, transform_hid_point};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, watch};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tracing::debug;

use crate::oauth::constant_time_eq;
use crate::ws::{compute_ws_accept_key, read_ws_text, write_ws_binary_frame, write_ws_text};

pub const LIVE_ENV: &str = "AGENT_IPHONE_LIVE";

// The numbers to tune with a real phone.

/// So long without any picture is a stream that died. The phone sends some even of a screen where
/// nothing moves.
const SILENT: Duration = Duration::from_secs(7);
/// So long without its first one is a phone that has none to give right now, or a stream that never
/// started.
const FIRST: Duration = Duration::from_secs(5);
/// Before trying the phone again.
const AGAIN: Duration = Duration::from_secs(1);
/// The phone takes touches from this long after the first of its picture.
const READY: Duration = Duration::from_millis(350);
/// A page with a finger down says that it's still there more often than this. After it, the finger goes
/// up.
const FINGER: Duration = Duration::from_millis(400);
/// So long after the owner's last touch or key, tools may do things again.
const TURN: Duration = Duration::from_secs(3);
/// How long a tool waits for that before it's told no.
const TOOL_WAITS: Duration = Duration::from_secs(2);
/// The owner's touch waits for a tool that's in the middle of something. After more than this the
/// screen may have changed under it, so it's forgotten.
const STALE: Duration = Duration::from_millis(300);
/// The keyboard on the phone's own screen comes back so long after the last key.
const KEYBOARD: Duration = Duration::from_secs(30);
/// How often a phone that's held sideways is asked which way.
const LOOK: Duration = Duration::from_secs(5);
/// Between two questions to the phone, whatever happens there.
const ASK: Duration = Duration::from_millis(500);
/// How often the screen is kept from going dark, and the stream from going to sleep.
const AWAKE: Duration = Duration::from_secs(10);
/// Without a first page for this long it ends.
const NOBODY: Duration = Duration::from_secs(10);
/// The same once a page has left. It has this long to come back.
const LEFT: Duration = Duration::from_secs(3);
/// The app switcher is Home twice, on an iPhone without that button too. This long between the two: 150
/// ms opens it (an iPhone 13 with iOS 27), and a second is Home and Home again. The swipe up from the
/// bottom edge that a hand does was never seen to open it from here.
const TWICE: Duration = Duration::from_millis(100);

/// In front of every frame, little end first: 1, whether it's a whole picture, two empty bytes, the
/// phone's own count for it (4 bytes, 400 more with every picture), and when it was sent from here (8 bytes, the
/// milliseconds since 1970 as a float).
const HEAD: usize = 16;
/// A connection that hasn't said who it is by then is closed.
const HELLO: Duration = Duration::from_secs(2);
/// The longest first line and header together.
const HELLO_BYTES: u64 = 8 * 1024;
/// The longest message a page sends.
const LONGEST: usize = 256 * 1024;
/// How long lifting the finger may take when it ends.
const LIFT: Duration = Duration::from_millis(1500);

/// Who may do something on the phone: the owner in the window, or a tool.
#[derive(Default)]
struct Turns {
    hand: Arc<Mutex<()>>,
    /// A tool is waiting.
    wanted: AtomicBool,
    knock: Notify,
    /// Forgetting what was on the screen before the owner's turn, maybe still going on.
    old: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

pub struct Live {
    turns: Arc<Turns>,
    running: Mutex<Option<Running>>,
}

struct Running {
    client: Arc<PhoneClient>,
    task: tokio::task::JoinHandle<()>,
    /// Every finger is up.
    lifted: watch::Receiver<bool>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What a page has to know, and where it has to come from.
struct Who {
    port: u16,
    token: String,
    origin: String,
    /// A page is watching.
    taken: AtomicBool,
}

impl Live {
    /// `None` unless this program was started for it.
    pub fn from_env() -> Option<Live> {
        let on = std::env::var(LIVE_ENV).is_ok_and(|v| v == "1");
        on.then(Live::new)
    }

    pub fn new() -> Live {
        Live {
            turns: Arc::default(),
            running: Mutex::new(None),
        }
    }

    /// `live/start` with `{"origin": "http://..."}`. It takes the place of one that's running.
    pub async fn start(&self, client: &Arc<PhoneClient>, params: &Value) -> Result<Value, String> {
        let origin = params["origin"].as_str().filter(|o| !o.is_empty());
        let origin = origin
            .ok_or("live/start needs the page's origin")?
            .to_string();
        self.stop().await;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await;
        let listener = listener.map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let half = || uuid::Uuid::new_v4().simple().to_string();
        let who = Arc::new(Who {
            port,
            token: half() + &half(),
            origin,
            taken: AtomicBool::new(false),
        });
        let answer = json!({"port": port, "token": who.token});
        let (up, lifted) = watch::channel(false);
        let task = run(
            client.clone(),
            listener,
            who,
            self.turns.clone(),
            up,
            lifted.clone(),
        );
        *self.running.lock().await = Some(Running {
            client: client.clone(),
            task: tokio::spawn(task),
            lifted,
        });
        Ok(answer)
    }

    /// `live/stop`. Every finger is up and the phone's screen is let go of when this returns.
    pub async fn stop(&self) {
        let Some(mut running) = self.running.lock().await.take() else {
            return;
        };
        if !running.task.is_finished() {
            running.task.abort();
            end(&running.client, &mut running.lifted).await;
        }
    }

    /// A tool wants to do something on the phone. It's the only one until it drops this.
    pub(crate) async fn tool(&self) -> Result<OwnedMutexGuard<()>, CoreError> {
        self.turns.wanted.store(true, Ordering::Release);
        self.turns.knock.notify_one();
        let mine = timeout(TOOL_WAITS, self.turns.hand.clone().lock_owned()).await;
        self.turns.wanted.store(false, Ordering::Release);
        let mine = mine.map_err(|_| {
            CoreError::coded(
                "OWNER_ACTIVE",
                "The owner is using the phone themselves right now. Nothing was done.",
            )
        })?;
        let old = self.turns.old.lock().ok().and_then(|mut old| old.take());
        if let Some(old) = old {
            let _ = old.await;
        }
        Ok(mine)
    }
}

impl Default for Live {
    fn default() -> Self {
        Self::new()
    }
}

/// The finger goes up first: the phone only takes that while its picture is still being sent.
async fn end(client: &PhoneClient, lifted: &mut watch::Receiver<bool>) {
    let _ = timeout(LIFT, lifted.wait_for(|up| *up)).await;
    client.close_live().await;
}

async fn run(
    client: Arc<PhoneClient>,
    listener: TcpListener,
    who: Arc<Who>,
    turns: Arc<Turns>,
    up: watch::Sender<bool>,
    mut lifted: watch::Receiver<bool>,
) {
    let (tx, mut pages) = mpsc::channel(1);
    let door = async {
        while let Ok((stream, _)) = listener.accept().await {
            let (who, tx) = (who.clone(), tx.clone());
            tokio::spawn(async move {
                if let Ok(Some(page)) = timeout(HELLO, let_in(stream, &who)).await {
                    let _ = tx.send(page).await;
                }
            });
        }
    };
    let (news, mut told) = mpsc::unbounded_channel();
    // Its own task, and it ends when nobody is left who could tell it something. So however this one
    // ends, the finger goes up.
    let (say, said) = mpsc::unbounded_channel();
    let work = Work::new(client.clone(), turns, news.clone());
    tokio::spawn(async move {
        work.go(said).await;
        let _ = up.send(true);
    });
    let watched = async {
        // The page takes a moment to load. The phone can be on its way meanwhile.
        let mut early = Some(client.open_live().await);
        let mut wait = NOBODY;
        while let Ok(Some(page)) = timeout(wait, pages.recv()).await {
            wait = LEFT;
            let (from, to) = page.into_split();
            let (to, seen) = (Mutex::new(to), Seen::default());
            while told.try_recv().is_ok() {}
            tokio::select! {
                () = listen(from, &say, &seen) => {}
                _ = pictures(&client, &to, &mut early, &say, &seen) => {}
                _ = tell(&to, &mut told) => {}
                () = watch_phone(&client, &news, &say, &seen) => {}
            }
            let _ = say.send((Instant::now(), Said::Gone));
            who.taken.store(false, Ordering::Release);
        }
    };
    tokio::select! {
        () = door => {}
        () = watched => {}
    }
    drop(say);
    end(&client, &mut lifted).await;
}

/// The page's first request, checked and answered. Whatever isn't our page gets no word why.
async fn let_in(stream: TcpStream, who: &Who) -> Option<TcpStream> {
    stream.set_nodelay(true).ok()?;
    let mut lines = BufReader::new(stream.take(HELLO_BYTES)).lines();
    let first = lines.next_line().await.ok()??;
    let mut head = std::collections::HashMap::new();
    while let Some(line) = lines.next_line().await.ok()?.filter(|l| !l.is_empty()) {
        let (name, value) = line.split_once(':')?;
        // The same one twice is no browser.
        if head
            .insert(name.trim().to_ascii_lowercase(), value.trim().to_string())
            .is_some()
        {
            return None;
        }
    }
    let mut stream = lines.into_inner().into_inner().into_inner();
    let has = |name: &str| head.get(name).map(String::as_str).unwrap_or_default();
    let token = first
        .strip_prefix("GET /live?")
        .and_then(|rest| rest.strip_suffix(" HTTP/1.1"))
        .unwrap_or_default();
    let ours = constant_time_eq(token.as_bytes(), who.token.as_bytes())
        && has("host") == format!("127.0.0.1:{}", who.port)
        && has("origin") == who.origin
        && has("upgrade").eq_ignore_ascii_case("websocket")
        && has("sec-websocket-version") == "13"
        && !has("sec-websocket-key").is_empty();
    let answer = if !ours {
        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
    } else if who.taken.swap(true, Ordering::AcqRel) {
        "HTTP/1.1 409 Conflict\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
    } else {
        let key = compute_ws_accept_key(has("sec-websocket-key"));
        let yes = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {key}\r\n\r\n"
        );
        if stream.write_all(yes.as_bytes()).await.is_err() {
            who.taken.store(false, Ordering::Release);
            return None;
        }
        return Some(stream);
    };
    let _ = stream.write_all(answer.as_bytes()).await;
    None
}

// The picture.

type Opened = Result<Option<LiveTap>, CoreError>;
type Page = Mutex<OwnedWriteHalf>;

/// What the picture says about the phone, for [`watch_phone`].
#[derive(Default)]
struct Seen {
    on: AtomicBool,
    /// It's wider than it's high.
    wide: AtomicBool,
    /// The owner has a finger on it.
    finger: AtomicBool,
    changed: Notify,
    /// The page needs a whole picture to go on from.
    whole: Notify,
}

async fn write(page: &Page, message: &Value) -> std::io::Result<()> {
    write_ws_text(&mut *page.lock().await, &message.to_string()).await
}

/// What the others have to say to the page.
async fn tell(page: &Page, told: &mut UnboundedReceiver<Value>) -> std::io::Result<()> {
    while let Some(message) = told.recv().await {
        write(page, &message).await?;
    }
    Ok(())
}

/// The picture, and why there's none, until the page is gone.
async fn pictures(
    client: &PhoneClient,
    page: &Page,
    early: &mut Option<Opened>,
    say: &Say,
    seen: &Seen,
) -> std::io::Result<()> {
    loop {
        let opened = match early.take() {
            Some(opened) => opened,
            None => client.open_live().await,
        };
        let why = match opened {
            Ok(Some(tap)) => {
                let _ = say.send((Instant::now(), Said::Stream(true)));
                seen.on.store(true, Ordering::Release);
                let why = play(client, page, tap, seen).await?;
                seen.on.store(false, Ordering::Release);
                let _ = say.send((Instant::now(), Said::Stream(false)));
                why
            }
            Ok(None) => "NO_VIDEO",
            Err(e) => why(client, &e).await,
        };
        write(page, &json!({"over": why})).await?;
        // A stream that went quiet still counts as open.
        client.close_live().await;
        sleep(AGAIN).await;
    }
}

/// Why the picture couldn't be opened, in a word the page knows.
async fn why(client: &PhoneClient, e: &CoreError) -> &'static str {
    let said = e.to_string();
    match e.code() {
        "DEVICE_LOCKED" => "LOCKED",
        "DEVICE_NOT_FOUND" | "TUNNEL_FAILED" | "CONNECTION_FAILED" | "NOT_CONNECTED" => {
            "UNREACHABLE"
        }
        // It reached the phone, and the phone hung up on it.
        _ if said.contains("RemotePairing v") => "NOT_PAIRED",
        _ if is_coredevice_error_9022(&said) => "BUSY",
        _ => match timeout(LOOK, client.live_status()).await {
            Ok(Ok(s)) if s.connected => match (s.ddi_mounted, s.locked) {
                (Some(false), _) => "NO_TOOLS",
                (_, Some(true)) => "LOCKED",
                _ => "FAILED",
            },
            _ => "UNREACHABLE",
        },
    }
}

/// One stream, until it's over. Says why.
async fn play(
    client: &PhoneClient,
    page: &Page,
    mut tap: LiveTap,
    seen: &Seen,
) -> std::io::Result<&'static str> {
    let mut kind = None;
    // The number of the frame the next one has to follow.
    let mut last = None;
    let mut awake = tokio::time::interval(AWAKE);
    let mut next = tap.latest.take();
    let mut heard = Instant::now();
    loop {
        if let Some(frame) = next.take() {
            if frame.is_keyframe {
                let now = frame.kind();
                if now.is_some() && now != kind {
                    if let Some((codec, width, height)) = &now {
                        let mut what = json!({"codec": codec, "width": width, "height": height});
                        let size = (u32::from(*width), u32::from(*height));
                        let screen = tap.screen.and_then(|s| screen_in(size, s));
                        if let Some(screen) = screen.filter(|s| *s != size) {
                            what["screen"] = json!(screen);
                        }
                        write(page, &json!({"video": what})).await?;
                        seen.wide.store(width > height, Ordering::Release);
                        seen.changed.notify_one();
                    }
                    kind = now;
                }
            }
            last = Some(frame.seq);
            let began = Instant::now();
            write_ws_binary_frame(&mut *page.lock().await, &message(&frame)).await?;
            let took = began.elapsed();
            if took >= STALL {
                debug!(target: TIMING, "stall {} ms: the page didn't take it", took.as_millis());
            }
        }
        let got = tokio::select! {
            got = timeout_at(heard + if last.is_some() { SILENT } else { FIRST }, tap.frames.recv()) => got,
            () = seen.whole.notified() => {
                tap.keyframe.ask();
                continue;
            }
            _ = awake.tick() => {
                client.live_goes_on().await;
                continue;
            }
        };
        match got {
            Ok(Ok(frame)) => {
                heard = Instant::now();
                if last.is_some_and(|l| frame.seq <= l) {
                    // Older than the picture it started with.
                    continue;
                }
                if frame.is_keyframe || last.is_some_and(|l| l + 1 == frame.seq) {
                    next = Some(frame);
                    continue;
                }
            }
            // This computer was too slow for some of them.
            Ok(Err(RecvError::Lagged(n))) => {
                debug!(target: TIMING, "{n} pictures left out: the page was too slow");
            }
            Ok(Err(RecvError::Closed)) => return Ok("CLOSED"),
            Err(_) => return Ok("SILENT"),
        }
        // What comes now builds on frames that never came.
        tap.keyframe.ask();
    }
}

fn message(frame: &LiveHevcFrame) -> Vec<u8> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let ms = now.map_or(0.0, |d| d.as_secs_f64() * 1000.0);
    let mut out = Vec::with_capacity(HEAD + frame.annex_b.len());
    out.extend_from_slice(&[1, u8::from(frame.is_keyframe), 0, 0]);
    out.extend_from_slice(&frame.rtp_timestamp.to_le_bytes());
    out.extend_from_slice(&ms.to_le_bytes());
    out.extend_from_slice(&frame.annex_b);
    out
}

/// Tells the page when the phone gets locked or unlocked, and the finger how the phone is held.
///
/// Asking the phone takes from the same line as the picture and the finger, and makes an event of its own.
/// So only an event about the lock leads to a question, or a phone that's held sideways, and there's
/// always a pause between two.
async fn watch_phone(client: &PhoneClient, news: &UnboundedSender<Value>, say: &Say, seen: &Seen) {
    let mut events = None;
    let mut locked = false;
    // Something happened to the lock, and the event doesn't say what.
    let mut unsure = false;
    let (mut next, mut soonest) = (Instant::now() + LOOK, Instant::now());
    let tell = |what: Said| {
        let _ = say.send((Instant::now(), what));
    };
    loop {
        if events.is_none() && seen.on.load(Ordering::Acquire) {
            events = client.subscribe_push_events().await;
        }
        let event = async {
            match events.as_mut() {
                Some(events) => {
                    let events: &mut tokio::sync::broadcast::Receiver<_> = events;
                    events.recv().await
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            // Everything that has happened by now first, then one question about all of it.
            biased;
            event = event => {
                match event.as_ref().map(about_lock) {
                    // What the owner does now could be meant for a screen that's gone.
                    Ok(Some(None)) if !unsure => {
                        unsure = true;
                        next = Instant::now();
                        tell(Said::Locked(true));
                    }
                    Ok(Some(Some(now))) => {
                        unsure = false;
                        tell(Said::Locked(now));
                        if std::mem::replace(&mut locked, now) != now {
                            let _ = news.send(json!({"locked": now}));
                        }
                    }
                    Err(RecvError::Closed) => events = None,
                    _ => {}
                }
                continue;
            }
            () = seen.changed.notified() => {
                if seen.wide.load(Ordering::Acquire) {
                    next = Instant::now();
                } else {
                    tell(Said::Held(Orientation::Portrait));
                }
                continue;
            }
            () = tokio::time::sleep_until(next.max(soonest)) => {}
        }
        let wide = seen.wide.load(Ordering::Acquire);
        let finger = seen.finger.load(Ordering::Acquire);
        if !unsure && (!wide || finger) {
            next = Instant::now() + if wide { ASK } else { LOOK };
            continue;
        }
        let phone = timeout(LOOK, client.live_status()).await;
        soonest = Instant::now() + ASK;
        next = Instant::now() + LOOK;
        let phone = phone.ok().and_then(Result::ok);
        if let Some(now) = phone.as_ref().and_then(|p| p.locked)
            && std::mem::replace(&mut locked, now) != now
        {
            let _ = news.send(json!({"locked": now}));
        }
        if std::mem::take(&mut unsure) {
            tell(Said::Locked(locked));
        }
        if let Some(phone) = phone.filter(|_| wide) {
            tell(Said::Held(match phone.orientation {
                Held::LandscapeRight => Orientation::LandscapeRight,
                _ => Orientation::LandscapeLeft,
            }));
        }
    }
}

/// Whether an event is about the phone's lock, and if it says so, whether it's locked now.
fn about_lock(event: &DarwinPushEvent) -> Option<Option<bool>> {
    use DarwinNotificationName as Name;
    if !matches!(event.notification, Name::Custom(_)) {
        debug!(target: TIMING, "event {}", event.notification.as_str());
    }
    match event.notification {
        Name::SpringBoardLockState => Some(event.state_value.map(|v| v != 0)),
        Name::KeybagLockStatus | Name::SpringBoardHasBlankedScreen => Some(None),
        _ => None,
    }
}

// The finger and the keys.

/// With when it came.
type Say = UnboundedSender<(Instant, Said)>;

#[derive(Debug, Clone, PartialEq)]
enum Said {
    /// One finger, or two. 0 to 1 of the picture.
    Touch(Finger, Vec<(f64, f64)>),
    /// The page is still there, and so is its finger.
    Here,
    Key(KeyChord),
    /// Typed.
    Text(String),
    /// From this computer's clipboard.
    Paste(String),
    Press(HardwareButton),
    Switcher,
    /// The picture is on, or it ended. This and the next two don't come from the page.
    Stream(bool),
    Held(Orientation),
    /// It's locked, or it may be: nothing is touched until it's sure that it isn't.
    Locked(bool),
    /// The owner has their hand off it: the page is gone, or something else has their attention.
    Gone,
}

/// What a page can say, each a small list: `["down", x, y]`, `["move", x, y]` and `["up", x, y]`, with
/// two more numbers for a second finger, `["here"]`, `["done"]`, `["key", "cmd+c"]`, `["text", "words"]`,
/// `["paste", "words"]` and `["press", "home"]`. Besides these there's [`WHOLE`].
fn heard(text: &str) -> Option<Said> {
    let all: Vec<Value> = serde_json::from_str(text).ok()?;
    let (what, rest) = all.split_first()?;
    let word = || rest.first().and_then(Value::as_str);
    let finger = match what.as_str()? {
        "down" => Finger::Down,
        "move" => Finger::Move,
        "up" => Finger::Up,
        "here" => return Some(Said::Here),
        "done" => return Some(Said::Gone),
        "key" => return Some(Said::Key(parse_key_combo(word()?).ok()?)),
        "text" => return Some(Said::Text(word()?.replace("\r\n", "\n"))),
        "paste" => return Some(Said::Paste(word()?.replace("\r\n", "\n"))),
        "press" => {
            return Some(match word()? {
                "home" => Said::Press(HardwareButton::Home),
                "lock" => Said::Press(HardwareButton::Lock),
                "volumeUp" => Said::Press(HardwareButton::VolumeUp),
                "volumeDown" => Said::Press(HardwareButton::VolumeDown),
                "switcher" => Said::Switcher,
                "spotlight" => Said::Key(parse_key_combo("cmd+space").ok()?),
                _ => return None,
            });
        }
        _ => return None,
    };
    let numbers: Option<Vec<f64>> = rest.iter().map(Value::as_f64).collect();
    let numbers = numbers.filter(|n| matches!(n.len(), 2 | 4))?;
    let at = numbers.as_chunks().0.iter();
    let at = at.map(|[x, y]| (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)));
    Some(Said::Touch(finger, at.collect()))
}

/// Its decoder lost its way.
const WHOLE: &str = r#"["whole"]"#;

/// Until the page is gone.
async fn listen(mut from: OwnedReadHalf, say: &Say, seen: &Seen) {
    while let Some(text) = read_ws_text(&mut from, LONGEST).await {
        if text == WHOLE {
            seen.whole.notify_one();
        } else if let Some(said) = heard(&text) {
            if let Said::Touch(what, _) = &said {
                seen.finger.store(*what != Finger::Up, Ordering::Release);
            }
            let _ = say.send((Instant::now(), said));
        }
    }
}

/// How one gesture went, for the notes on time.
#[derive(Default)]
struct Gesture {
    sent: u32,
    /// Moves that were overtaken by a newer one.
    merged: u32,
    /// The longest between the page saying something and sending it to the phone.
    waited: Duration,
    /// The longest for one to leave.
    sending: Duration,
}

impl Gesture {
    fn done(&mut self) {
        let Gesture {
            sent,
            merged,
            waited,
            sending,
        } = std::mem::take(self);
        let (waited, sending) = (waited.as_millis(), sending.as_millis());
        debug!(
            target: TIMING,
            "finger {sent} sent, {merged} merged, waited {waited} ms at most, sending {sending} ms at most"
        );
    }
}

/// Everything the owner has on the phone: the finger that's down, the keyboard, and the turn.
struct Work {
    client: Arc<PhoneClient>,
    turns: Arc<Turns>,
    news: UnboundedSender<Value>,
    /// The picture is on. Without it the phone takes nothing.
    on: bool,
    locked: bool,
    hands: Option<Box<dyn Hands>>,
    gesture: Gesture,
    /// Where fingers are, on the phone held upright.
    down: Vec<(f64, f64)>,
    /// Fingers that were still down when the picture ended. The phone may not have heard that they
    /// went up.
    left: Vec<(f64, f64)>,
    keyboard: bool,
    held: Orientation,
    mine: Option<OwnedMutexGuard<()>>,
    /// What came before doesn't count any more.
    since: Instant,
}

impl Work {
    fn new(client: Arc<PhoneClient>, turns: Arc<Turns>, news: UnboundedSender<Value>) -> Work {
        Work {
            client,
            turns,
            news,
            on: false,
            locked: false,
            hands: None,
            gesture: Gesture::default(),
            down: Vec::new(),
            left: Vec::new(),
            keyboard: false,
            held: Orientation::Portrait,
            mine: None,
            since: Instant::now(),
        }
    }

    async fn go(mut self, mut said: UnboundedReceiver<(Instant, Said)>) {
        let mut awake = tokio::time::interval(AWAKE);
        // The last word from the page, and the last thing the owner did.
        let (mut heard, mut used) = (Instant::now(), Instant::now());
        let mut next = None;
        loop {
            let wanted = self.turns.wanted.load(Ordering::Acquire);
            let fingers = self.hands.is_some() && !self.down.is_empty();
            let until = if fingers {
                heard + FINGER
            } else if self.mine.is_none() {
                Instant::now() + LOOK
            } else if self.keyboard && !wanted {
                used + KEYBOARD
            } else {
                used + TURN
            };
            let got = match next.take() {
                Some(got) => Ok(Some(got)),
                None => tokio::select! {
                    biased;
                    got = timeout_at(until, said.recv()) => got,
                    () = self.turns.knock.notified() => continue,
                    _ = awake.tick() => {
                        if let Some(hands) = &mut self.hands {
                            let _ = hands.awake().await;
                        }
                        continue;
                    }
                },
            };
            let (at, mut said_now) = match got {
                Ok(Some(got)) => got,
                Ok(None) => break,
                Err(_) if fingers => {
                    self.lift().await;
                    continue;
                }
                Err(_) => {
                    self.hand_over().await;
                    continue;
                }
            };
            match said_now {
                Said::Stream(on) => {
                    // Whatever was open belongs to a stream that's gone.
                    self.left.extend(self.down.iter());
                    self.let_go().await;
                    self.hands = None;
                    (self.on, self.locked) = (on, false);
                    if on {
                        self.open().await;
                        tokio::time::sleep_until(at + READY).await;
                        self.down = std::mem::take(&mut self.left);
                        self.lift().await;
                    }
                    continue;
                }
                Said::Held(held) => {
                    self.held = held;
                    continue;
                }
                Said::Locked(now) => {
                    self.locked = now;
                    if now {
                        self.let_go().await;
                    }
                    continue;
                }
                Said::Gone => {
                    self.let_go().await;
                    self.hand_over().await;
                    continue;
                }
                Said::Here => {
                    heard = Instant::now();
                    continue;
                }
                Said::Touch(Finger::Move, _) => {
                    // Behind: only where it is by now matters.
                    while let Ok(got) = said.try_recv() {
                        match got.1 {
                            Said::Touch(Finger::Move, _) => {
                                said_now = got.1;
                                self.gesture.merged += 1;
                            }
                            Said::Here => {}
                            _ => {
                                next = Some(got);
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
            heard = Instant::now();
            if !self.on || self.locked || at < self.since || !self.take().await {
                continue;
            }
            if self.hands.is_none() && !matches!(said_now, Said::Touch(Finger::Move, _)) {
                self.open().await;
            }
            self.gesture.waited = self.gesture.waited.max(at.elapsed());
            self.act(said_now).await;
            used = Instant::now();
        }
        self.let_go().await;
        self.hand_over().await;
    }

    /// Whether what the owner just did still counts.
    async fn take(&mut self) -> bool {
        if self.mine.is_some() {
            return true;
        }
        // Whatever a tool knows about the screen is old now. Not worth waiting for.
        let client = self.client.clone();
        tokio::spawn(async move { client.owner_was_here().await });
        let mut turn = std::pin::pin!(self.turns.hand.clone().lock_owned());
        if let Ok(mine) = timeout(STALE, &mut turn).await {
            self.mine = Some(mine);
            return true;
        }
        // The next tool finds it taken, so this is one step of one tool.
        let _ = self.news.send(json!({"busy": true}));
        self.mine = Some(turn.await);
        let _ = self.news.send(json!({"busy": false}));
        self.since = Instant::now();
        false
    }

    /// Tools may do things again, and see what the owner did.
    async fn hand_over(&mut self) {
        if self.mine.is_none() {
            return;
        }
        self.keyboard_away().await;
        // Behind whoever reads the screen now, so the next tool waits for it and not the owner.
        let client = self.client.clone();
        let old = tokio::spawn(async move { client.owner_was_here().await });
        if let Ok(mut place) = self.turns.old.lock() {
            *place = Some(old);
        }
        self.mine = None;
    }

    async fn open(&mut self) {
        self.keyboard = false;
        match self.client.open_hands().await {
            Ok(hands) => self.hands = hands,
            Err(e) => tracing::warn!("no touch for the live window: {}", e.code()),
        }
    }

    /// Something didn't reach the phone: a new connection, and up with what was down.
    async fn again(&mut self) {
        self.open().await;
        self.lift().await;
    }

    /// Up with every finger. Without a connection it's done once there's one again.
    async fn lift(&mut self) {
        if let Some(hands) = &mut self.hands
            && !self.down.is_empty()
        {
            let _ = hands.touch(Finger::Up, &self.down).await;
            self.down.clear();
        }
    }

    async fn keyboard_away(&mut self) {
        if let Some(hands) = &mut self.hands
            && std::mem::take(&mut self.keyboard)
        {
            let _ = hands.keyboard_away().await;
        }
    }

    async fn let_go(&mut self) {
        self.lift().await;
        self.keyboard_away().await;
    }

    async fn act(&mut self, said: Said) {
        let done = match said {
            Said::Touch(what, at) => return self.touch(what, &at).await,
            Said::Key(k) => self.key(&k.modifiers, k.usage).await,
            Said::Text(text) => self.text(&text).await,
            Said::Paste(text) => self.paste(&text, false).await,
            Said::Press(button) => self.button(button).await,
            Said::Switcher => {
                let once = self.button(HardwareButton::Home).await;
                sleep(TWICE).await;
                once && self.button(HardwareButton::Home).await
            }
            _ => true,
        };
        if !done {
            self.again().await;
        }
    }

    async fn touch(&mut self, what: Finger, at: &[(f64, f64)]) {
        match what {
            // The page lost track of one.
            Finger::Down => self.lift().await,
            _ if self.down.len() != at.len() => return,
            _ => {}
        }
        let held = self.held;
        let at: Vec<_> = at
            .iter()
            .map(|&(x, y)| transform_hid_point(x, y, held).unwrap_or((x, y)))
            .collect();
        let Some(hands) = &mut self.hands else {
            return;
        };
        if what != Finger::Up {
            // Before it's sent, so that it goes up again even if it only seems to have failed.
            self.down.clone_from(&at);
        }
        let began = Instant::now();
        let sent = hands.touch(what, &at).await;
        self.gesture.sent += 1;
        self.gesture.sending = self.gesture.sending.max(began.elapsed());
        if sent.is_err() {
            self.again().await;
        } else if what == Finger::Up {
            self.down.clear();
            self.gesture.done();
        }
    }

    async fn button(&mut self, which: HardwareButton) -> bool {
        match &mut self.hands {
            Some(hands) => hands.button(which).await.is_ok(),
            None => true,
        }
    }

    async fn key(&mut self, modifiers: &[u16], usage: u16) -> bool {
        let Some(hands) = &mut self.hands else {
            return true;
        };
        self.keyboard = true;
        hands.key(modifiers, usage).await.is_ok()
    }

    async fn paste(&mut self, text: &str, give_back: bool) -> bool {
        let Some(hands) = self.hands.as_mut().filter(|_| !text.is_empty()) else {
            return true;
        };
        self.keyboard = true;
        hands.paste(text, give_back).await.is_ok()
    }

    /// Key by key, like on a keyboard. What no key makes (accents, emoji) goes by the clipboard, in
    /// between and in order.
    async fn text(&mut self, text: &str) -> bool {
        let mut rest = text;
        while let Some(c) = rest.chars().next() {
            let done = if let Some((shift, usage)) = ascii_char_to_hid(c) {
                rest = &rest[c.len_utf8()..];
                let modifiers: &[u16] = if shift { &[MOD_LEFT_SHIFT] } else { &[] };
                self.key(modifiers, usage).await
            } else {
                let end = rest.find(|c| ascii_char_to_hid(c).is_some());
                let (now, later) = rest.split_at(end.unwrap_or(rest.len()));
                rest = later;
                self.paste(now, true).await
            };
            if !done {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use agent_iphone_core::{ControlPolicy, MockPhoneBackend};

    use super::*;

    const PAGE: &str = "http://tauri.localhost";

    async fn started() -> (Live, u16, String) {
        let live = Live::new();
        let client = Arc::new(PhoneClient::mock(false, false));
        let got = live.start(&client, &json!({"origin": PAGE})).await.unwrap();
        let port = got["port"].as_u64().unwrap() as u16;
        (live, port, got["token"].as_str().unwrap().to_string())
    }

    /// The first line that comes back, and the connection.
    async fn knock(
        port: u16,
        token: &str,
        host: &str,
        origin: &str,
    ) -> (String, BufReader<TcpStream>) {
        let mut to = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let ask = format!(
            "GET /live?{token} HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
        );
        to.write_all(ask.as_bytes()).await.unwrap();
        let mut from = BufReader::new(to);
        let mut line = String::new();
        let _ = from.read_line(&mut line).await;
        (line, from)
    }

    #[tokio::test]
    async fn only_our_page_with_the_token_gets_in_and_only_one() {
        let (_live, port, token) = started().await;
        let host = format!("127.0.0.1:{port}");
        let wrong = "0".repeat(token.len());
        for (token, host, origin) in [
            (wrong.as_str(), host.as_str(), PAGE),
            ("", &host, PAGE),
            (&token, &host, "http://evil.example"),
            (&token, &host, "null"),
            (&token, "evil.example", PAGE),
            (&token, &format!("localhost:{port}"), PAGE),
        ] {
            let (line, _) = knock(port, token, host, origin).await;
            assert!(line.contains(" 403 "), "{line} for {host} {origin}");
        }
        let (line, first) = knock(port, &token, &host, PAGE).await;
        assert!(line.contains(" 101 "), "{line}");
        let (line, _) = knock(port, &token, &host, PAGE).await;
        assert!(line.contains(" 409 "), "{line}");
        // Once the first is gone, the next may.
        drop(first);
        let again = async {
            while !knock(port, &token, &host, PAGE).await.0.contains(" 101 ") {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(Duration::from_secs(5), again).await.unwrap();
    }

    #[tokio::test]
    async fn stopping_closes_the_door() {
        let (live, port, _) = started().await;
        live.stop().await;
        let gone = async {
            while TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(Duration::from_secs(5), gone).await.unwrap();
    }

    #[tokio::test]
    async fn the_status_bar_is_told_when_there_is_news_and_not_otherwise() {
        let mut server = crate::McpServer::new(Arc::new(PhoneClient::mock(true, false)), None);
        server.live = Some(Live::new());
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(theirs);
        let running = tokio::spawn(Arc::new(server).run_io(reader, writer));
        let (out, mut to) = tokio::io::split(ours);
        let mut out = tokio::io::BufReader::new(out).lines();
        let mut next = async || {
            let line = timeout(Duration::from_millis(300), out.next_line())
                .await
                .ok()?;
            serde_json::from_str::<Value>(&line.unwrap()?).ok()
        };
        assert_eq!(next().await, None);
        let ask =
            json!({"jsonrpc": "2.0", "id": 1, "method": "live/status", "params": {"on": true}});
        to.write_all(format!("{ask}\n").as_bytes()).await.unwrap();
        let (one, two) = (next().await.unwrap(), next().await.unwrap());
        // In whichever order they come.
        let (answer, told) = if one["id"] == 1 {
            (one, two)
        } else {
            (two, one)
        };
        assert_eq!(told["method"], "live/status");
        assert_eq!(told["params"], answer["result"]);
        assert_eq!(told["params"]["focus"]["name"], "Do Not Disturb");
        assert_eq!(next().await, None);
        drop((to, out));
        running.abort();
    }

    #[tokio::test]
    async fn no_program_that_was_not_started_for_it_can_ask() {
        let client = Arc::new(PhoneClient::mock(true, false));
        let server = crate::McpServer::new(client, None);
        for method in ["live/start", "live/stop", "live/status"] {
            let ask =
                json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": {"origin": PAGE}});
            let answer = server.handle_json_line(&ask.to_string()).await.unwrap();
            assert_eq!(answer["error"]["code"], -32601, "{answer}");
        }
        assert!(server.tools().iter().all(|t| !t.name.contains("live")));
    }

    /// A made-up phone with its picture on, and the owner at the window.
    struct Desk {
        client: Arc<PhoneClient>,
        phone: Arc<MockPhoneBackend>,
        live: Live,
        say: Say,
        news: UnboundedReceiver<Value>,
    }

    impl Desk {
        fn new(allow_control: bool) -> Desk {
            let phone = Arc::new(MockPhoneBackend::default());
            let policy = ControlPolicy::new(allow_control, false);
            let client = Arc::new(PhoneClient::new(phone.clone(), policy));
            let live = Live::new();
            let (tell, news) = mpsc::unbounded_channel();
            let (say, said) = mpsc::unbounded_channel();
            tokio::spawn(Work::new(client.clone(), live.turns.clone(), tell).go(said));
            let _ = say.send((Instant::now(), Said::Stream(true)));
            Desk {
                client,
                phone,
                live,
                say,
                news,
            }
        }

        fn page(&self, text: &str) {
            let said = heard(text).unwrap_or_else(|| panic!("{text}"));
            let _ = self.say.send((Instant::now(), said));
        }

        /// What the phone was told by the owner's hands.
        async fn did(&self) -> Vec<Value> {
            let all = self.phone.actions.lock().await;
            let ours = all.iter().filter(|a| a.kind == "owner");
            ours.map(|a| a.detail.clone()).collect()
        }

        /// The same, once there are this many.
        async fn did_all(&self, n: usize) -> Vec<Value> {
            for _ in 0..500 {
                if self.did().await.len() >= n {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
            self.did().await
        }
    }

    #[test]
    fn only_what_a_page_may_say_is_heard() {
        let at = |x, y| vec![(x, y)];
        let ok = [
            (
                r#"["down",0.5,0.25]"#,
                Said::Touch(Finger::Down, at(0.5, 0.25)),
            ),
            // Dragged out of the window.
            (
                r#"["move",1.5,-3]"#,
                Said::Touch(Finger::Move, at(1.0, 0.0)),
            ),
            (r#"["here"]"#, Said::Here),
            (r#"["press","lock"]"#, Said::Press(HardwareButton::Lock)),
        ];
        for (text, said) in ok {
            assert_eq!(heard(text), Some(said), "{text}");
        }
        for text in [
            "",
            "{}",
            "[]",
            r#"["down"]"#,
            r#"["down",0.5]"#,
            r#"["down",0.5,0.5,0.5]"#,
            r#"["down","0.5","0.5"]"#,
            r#"["press","approve"]"#,
            r#"["key","nonsense+x"]"#,
            r#"["stream",true]"#,
        ] {
            assert_eq!(heard(text), None, "{text}");
        }
    }

    #[tokio::test]
    async fn a_finger_goes_down_moves_and_goes_up_as_it_happens() {
        let desk = Desk::new(true);
        desk.page(r#"["down",0.5,0.5]"#);
        assert_eq!(desk.did_all(1).await, [json!(["down", [[0.5, 0.5]]])]);
        desk.page(r#"["move",0.5,0.4]"#);
        desk.page(r#"["move",0.5,0.3]"#);
        desk.page(r#"["up",0.5,0.3]"#);
        let did = desk.did_all(3).await;
        // Moves that came all at once may be one, with where the finger is by now.
        assert_eq!(did[did.len() - 2], json!(["move", [[0.5, 0.3]]]));
        assert_eq!(did[did.len() - 1], json!(["up", [[0.5, 0.3]]]));
        // Held sideways, the picture's top left corner is another corner of the phone.
        let _ = desk
            .say
            .send((Instant::now(), Said::Held(Orientation::LandscapeLeft)));
        desk.page(r#"["down",0.0,0.25]"#);
        assert_eq!(
            desk.did_all(did.len() + 1).await[did.len()],
            json!(["down", [[0.75, 0.0]]])
        );
    }

    #[tokio::test]
    async fn a_finger_never_stays_down() {
        // The page says nothing more: closed, crashed, or stuck.
        let desk = Desk::new(true);
        desk.page(r#"["down",0.5,0.5]"#);
        for _ in 0..8 {
            sleep(Duration::from_millis(100)).await;
            desk.page(r#"["here"]"#);
        }
        assert_eq!(desk.did().await.len(), 1, "it's still held");
        let quiet = Instant::now();
        assert_eq!(desk.did_all(2).await[1], json!(["up", [[0.5, 0.5]]]));
        assert!(quiet.elapsed() < Duration::from_millis(500));

        // The page is gone.
        let desk = Desk::new(true);
        desk.page(r#"["down",0.5,0.5]"#);
        desk.did_all(1).await;
        let _ = desk.say.send((Instant::now(), Said::Gone));
        assert_eq!(desk.did_all(2).await[1][0], "up");

        // The channel is stopped.
        let mut desk = Desk::new(true);
        desk.page(r#"["down",0.5,0.5]"#);
        desk.did_all(1).await;
        desk.say = mpsc::unbounded_channel().0;
        assert_eq!(desk.did_all(2).await[1][0], "up");

        // The picture ends, and the phone may not have heard that it went up.
        let desk = Desk::new(true);
        desk.page(r#"["down",0.5,0.5]"#);
        desk.did_all(1).await;
        let _ = desk.say.send((Instant::now(), Said::Stream(false)));
        assert_eq!(desk.did_all(2).await[1][0], "up");
        let _ = desk.say.send((Instant::now(), Said::Stream(true)));
        assert_eq!(desk.did_all(3).await[2], json!(["up", [[0.5, 0.5]]]));

        // The page forgot one.
        let desk = Desk::new(true);
        desk.page(r#"["down",0.5,0.5]"#);
        desk.page(r#"["down",0.1,0.1]"#);
        let did = desk.did_all(3).await;
        assert_eq!([&did[0][0], &did[1][0], &did[2][0]], ["down", "up", "down"]);
    }

    #[tokio::test]
    async fn what_is_typed_arrives_whole_and_in_order() {
        let desk = Desk::new(true);
        desk.page(r#"["text","aB"]"#);
        desk.page(r#"["text","\u00e9\u00e9n"]"#);
        desk.page(r#"["key","cmd+c"]"#);
        desk.page(r#"["paste","one\r\ntwo"]"#);
        assert_eq!(
            desk.did_all(6).await,
            [
                json!(["key", [], 0x04]),
                json!(["key", [MOD_LEFT_SHIFT], 0x05]),
                // No key makes these. The clipboard the phone had comes back.
                json!(["paste", "\u{e9}\u{e9}", true]),
                json!(["key", [], 0x11]),
                json!(["key", [0xE3], 0x06]),
                json!(["paste", "one\ntwo", false]),
            ]
        );
        // The phone's own keyboard is back once the page is gone.
        let _ = desk.say.send((Instant::now(), Said::Gone));
        assert_eq!(desk.did_all(7).await[6], json!(["keyboard away"]));
    }

    #[tokio::test]
    async fn the_buttons() {
        let desk = Desk::new(true);
        desk.page(r#"["press","home"]"#);
        desk.page(r#"["press","spotlight"]"#);
        desk.page(r#"["press","switcher"]"#);
        let home = json!(["button", "Home"]);
        let spotlight = json!(["key", [0xE3], 0x2C]);
        let did = desk.did_all(4).await;
        // The app switcher is Home twice.
        assert_eq!(did, [home.clone(), spotlight, home.clone(), home]);
    }

    #[tokio::test]
    async fn one_at_a_time_and_the_owner_first() {
        let mut desk = Desk::new(true);
        let mut server = crate::McpServer::new(desk.client.clone(), None);
        server.live = Some(std::mem::take(&mut desk.live));
        let live = server.live.as_ref().unwrap();
        let home = json!({"action": "home"});
        desk.page(r#"["down",0.5,0.5]"#);
        desk.page(r#"["up",0.5,0.5]"#);
        desk.did_all(2).await;

        // A tool that would do something is told no, one that reads isn't.
        let tools = async { server.call_tool("phone_act", home.clone()).await };
        let reads = async { server.call_tool("phone_status", json!({})).await };
        let (no, read) = tokio::join!(tools, reads);
        assert!(no.to_string().contains("OWNER_ACTIVE"), "{no}");
        assert_eq!(no["isError"], true);
        assert!(!read.to_string().contains("OWNER_ACTIVE"), "{read}");
        // Nor what the status bar shows.
        let ask =
            json!({"jsonrpc": "2.0", "id": 1, "method": "live/status", "params": {"on": true}});
        let bar = server.handle_json_line(&ask.to_string()).await.unwrap();
        assert_eq!(
            bar["result"]["lines"][0]["signal"]["lte"]["rsrp"], -114,
            "{bar}"
        );
        // Stopping never waits.
        let pause = server
            .call_tool("phone_estop", json!({"action": "status"}))
            .await;
        assert!(!pause.to_string().contains("OWNER_ACTIVE"), "{pause}");

        // Once the owner is done it may.
        sleep(TURN).await;
        let turn = live.tool().await.unwrap();
        // Now the owner waits for that one step, and the page knows.
        desk.page(r#"["down",0.2,0.2]"#);
        desk.page(r#"["up",0.2,0.2]"#);
        assert_eq!(desk.news.recv().await.unwrap(), json!({"busy": true}));
        assert_eq!(desk.did().await.len(), 2);
        drop(turn);
        assert_eq!(desk.news.recv().await.unwrap(), json!({"busy": false}));
        // That tap was meant for a screen that's gone. The next one counts.
        desk.page(r#"["down",0.3,0.3]"#);
        assert_eq!(desk.did_all(3).await[2], json!(["down", [[0.3, 0.3]]]));

        // They look at something else, like the card for what a tool wants: its turn, at once.
        desk.page(r#"["done"]"#);
        let began = Instant::now();
        live.tool().await.unwrap();
        assert!(began.elapsed() < TURN / 4);
        assert_eq!(desk.did().await[3], json!(["up", [[0.3, 0.3]]]));
    }

    #[tokio::test]
    async fn the_phone_is_asked_about_its_lock_and_not_after_every_event() {
        let desk = Desk::new(true);
        let asked = || desk.phone.status_count.load(Ordering::Relaxed);
        let happens = |name: &str| {
            desk.phone.emit_mock_push(DarwinPushEvent {
                notification: DarwinNotificationName::parse(name),
                state_value: None,
                aod_state: None,
                seq: 0,
            });
        };
        let lock = "com.apple.springboard.lockstate";
        let seen = Seen::default();
        seen.on.store(true, Ordering::Release);
        let (news, mut told) = mpsc::unbounded_channel();
        let phone = async {
            sleep(Duration::from_millis(50)).await;
            desk.page(r#"["down",0.5,0.5]"#);
            desk.did_all(1).await;
            for _ in 0..300 {
                happens("aod.state");
                happens("com.apple.springboard.frontmostApplicationChanged");
                tokio::task::yield_now().await;
            }
            sleep(Duration::from_millis(100)).await;
            assert_eq!((asked(), desk.did().await.len()), (0, 1));

            // The event only says that something about the lock changed. The finger goes up at once.
            let began = Instant::now();
            happens(lock);
            assert_eq!(desk.did_all(2).await[1][0], "up");
            assert!(began.elapsed() < Duration::from_millis(100));
            // The answer makes an event too, like on the real phone, and that doesn't count.
            for _ in 0..100 {
                sleep(Duration::from_millis(10)).await;
                happens(lock);
            }
            let most = began.elapsed().as_millis() / ASK.as_millis() + 2;
            assert!((1..=most).contains(&(asked() as u128)), "{}", asked());
            sleep(ASK + Duration::from_millis(100)).await;
            let until = asked();
            sleep(ASK * 2).await;
            assert_eq!(asked(), until, "it goes on by itself");

            // It wasn't locked, so the finger works again. Then it is.
            desk.page(r#"["down",0.4,0.4]"#);
            assert_eq!(desk.did_all(3).await[2][0], "down");
            assert!(told.try_recv().is_err());
            *desk.phone.locked.lock().await = Some(true);
            happens(lock);
            assert_eq!(told.recv().await, Some(json!({"locked": true})));
            desk.did_all(4).await;
            desk.page(r#"["down",0.3,0.3]"#);
            sleep(Duration::from_millis(100)).await;
            assert_eq!(
                desk.did().await.len(),
                4,
                "nothing is touched on a locked phone"
            );
            *desk.phone.locked.lock().await = Some(false);
            happens(lock);
            assert_eq!(told.recv().await, Some(json!({"locked": false})));
            sleep(Duration::from_millis(50)).await;
            desk.page(r#"["down",0.2,0.2]"#);
            assert_eq!(desk.did_all(5).await[4], json!(["down", [[0.2, 0.2]]]));

            // Which way it's held can wait until the finger is up.
            let until = asked();
            seen.finger.store(true, Ordering::Release);
            seen.wide.store(true, Ordering::Release);
            seen.changed.notify_one();
            sleep(ASK * 3).await;
            assert_eq!(asked(), until);
            seen.finger.store(false, Ordering::Release);
            sleep(ASK * 2).await;
            assert_eq!(asked(), until + 1);
        };
        tokio::select! {
            () = watch_phone(&desk.client, &news, &desk.say, &seen) => {}
            () = phone => {}
        }
    }

    #[tokio::test]
    async fn the_page_hears_how_much_of_the_picture_is_the_screen() {
        // One red picture of 64 by 128, as a phone would send it.
        const RED: &str = "0000000140010c01ffff0408000003009fa800000300001eba0240000000014201010408\
            000003009fa800000300001ea020808165ba924caf0168080000030008000003000840000000014401c172b0\
            22400000012801af78eb0201ffedd1fff693e97b61ad454611ee4aa6";
        let annex_b = (0..RED.len()).step_by(2);
        let annex_b = annex_b.map(|i| u8::from_str_radix(&RED[i..i + 2], 16).unwrap());
        let latest = LiveHevcFrame {
            seq: 1,
            rtp_timestamp: 0,
            is_keyframe: true,
            width: None,
            height: None,
            annex_b: annex_b.collect(),
        };
        let client = PhoneClient::mock(false, false);
        for (screen, said) in [
            (Some((63, 126)), json!([63, 126])),
            (Some((64, 128)), Value::Null),
            (Some((1320, 2868)), Value::Null),
            (None, Value::Null),
        ] {
            let door = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let page = TcpStream::connect(door.local_addr().unwrap())
                .await
                .unwrap();
            let (_, to) = door.accept().await.unwrap().0.into_split();
            // Closed, so it ends after that one picture.
            let (_, frames) = tokio::sync::broadcast::channel(1);
            let tap = LiveTap {
                latest: Some(latest.clone()),
                frames,
                keyframe: Default::default(),
                screen,
                hands: None,
            };
            let over = play(&client, &Mutex::new(to), tap, &Seen::default()).await;
            assert_eq!(over.unwrap(), "CLOSED");
            let mut page = BufReader::new(page);
            let mut head = [0; 2];
            page.read_exact(&mut head).await.unwrap();
            let mut text = vec![0; usize::from(head[1])];
            page.read_exact(&mut text).await.unwrap();
            let video = &serde_json::from_slice::<Value>(&text).unwrap()["video"];
            assert_eq!(
                (&video["width"], &video["height"]),
                (&json!(64), &json!(128))
            );
            assert_eq!(video["screen"], said, "{screen:?}");
        }
    }

    #[tokio::test]
    async fn without_leave_to_use_the_phone_it_only_shows() {
        let desk = Desk::new(false);
        desk.page(r#"["down",0.5,0.5]"#);
        desk.page(r#"["text","a"]"#);
        desk.page(r#"["press","home"]"#);
        sleep(READY + Duration::from_millis(200)).await;
        assert!(desk.did().await.is_empty());
    }
}
