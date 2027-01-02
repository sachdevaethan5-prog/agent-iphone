// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 sachdevaethan5-prog
//
// Not part of agent-iphone 0.4.31. Added on 2026-12-25. Last changed on 2027-01-01.

//! What the phone's status bar shows: how strong each cellular line and the Wi-Fi are, the battery, whose
//! lines they are, and the Focus that's on.
//!
//! The battery and the carriers are asked for (`lockdownd`). The rest only the phone's own log says, so
//! that's listened to ([`Watch`]): never the whole of it, which is a hundred times as much, but three
//! processes by their pids, each over a connection of its own. Two of them stay: [`FOCUS`], which costs
//! nothing while nothing happens, and [`LINES`] for as long as somebody asks, about 2 KB a second. So both
//! lines are known as soon as the phone knows it. [`WIFI`] says much more, and only gets a moment each time
//! somebody asks.
//!
//! Whoever asked is told when something was heard ([`Told`]). Nothing here looks at a clock meanwhile, but
//! for [`STILL_THERE`].
//!
//! Nothing of the log leaves this file but what's in [`Heard`], and which conversation a text is from
//! ([`a_text`]), in the numbers the phone makes up for that. It isn't kept, and never put in a message or a
//! log line here.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use idevice::rsd::RsdHandshake;
use idevice::services::lockdown::LockdownClient;
use idevice::services::os_trace_relay::OsTraceRelayClient;
use idevice::{Idevice, IdeviceError};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, watch};
use tokio::time::{sleep, timeout};

use crate::error::ProtocolResult;
use crate::push_engine::{DARWIN_NOTIFY_POWER_SOURCE, DarwinPushEvent};
use crate::session::TunnelTransport;

/// For whoever asked: what's known ([`Heard::json`]) every time something new was heard, and each text that
/// came ([`a_text`]).
pub type Told = broadcast::Sender<Value>;

/// A process whose lines are read, and what for.
struct Source {
    process: &'static str,
    /// The category of a line, and its text.
    hear: fn(&mut Heard, &str, &str),
}
/// How strong both lines are. While the phone is used it says that every few seconds.
const LINES: Source = Source {
    process: "CommCenter",
    hear: Heard::cellular,
};
const WIFI: Source = Source {
    process: "wifid",
    hear: Heard::wifi,
};
/// It says something when the Focus changes or a notification comes, and is quiet otherwise.
const FOCUS: Source = Source {
    process: "donotdisturbd",
    hear: Heard::focus,
};
/// How long the Wi-Fi's strength is waited for. What wasn't heard by then keeps its old time.
const LOOK: Duration = Duration::from_secs(12);
/// How long the two that always say something may be quiet at first. While the phone sleeps the modem was
/// heard to say nothing for a minute and a half, and ending all of it for that would lose the texts that
/// come just then.
const SILENT: Duration = Duration::from_secs(180);
/// How long the phone may take to answer a question. Its log service answers nobody while it's stuck.
const ANSWER: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 8000 });
/// Between two of them, for the phone to be done with the one before.
const APART: Duration = Duration::from_millis(500);
/// Without a look for so long, the battery is asked for: a phone that's gone says nothing, and neither does
/// one where nothing happens.
const STILL_THERE: Duration = Duration::from_secs(15 * 60);
/// How often, at most, the phone is asked whether the one that says the Focus and the texts is still the
/// same process. Nothing tells when it isn't: it's just never heard again.
const SAME: Duration = Duration::from_secs(5 * 60);
/// Whoever wants to see all this asks again every minute. When nobody has for longer, nobody's there to see
/// it, and the lines aren't listened to until somebody asks.
const ASKED: Duration = Duration::from_secs(150);
/// Log messages only, no activities or signposts.
const LOG: u32 = 4;
/// `StreamFlags`, as it always was here but for one bit, 0x20. While that's set, every process on the phone
/// writes its info and debug lines too, whoever is listened to. All that's read here is a notice or an
/// error, and those come either way.
const QUIET: u32 = 60 & !0x20;
/// One answer or one line of the log is never longer than this.
const BIGGEST: usize = 8 * 1024 * 1024;
/// A line of the log: so many bytes of numbers, then its strings.
const HEADER: usize = 129;
/// In front of every message from the modem: 6 bytes of QMUX, 7 of the service's own.
const QMI: usize = 13;
/// What an RSRP can be, in dBm. The modem says -32768 when there's none, and 0 while it changes over.
const RSRP: std::ops::Range<i16> = -160..-20;

/// How strong one line is, in dBm, dB and dB. The two can be there at once: 5G beside LTE.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Signal {
    /// RSRP, RSRQ, SNR.
    lte: Option<(i16, i8, f64)>,
    /// RSRP, SNR.
    nr: Option<(i16, f64)>,
}

/// A Focus, by its own id and name.
type Mode = (String, String);

/// Everything that's known, and since when.
#[derive(Default)]
struct Heard {
    signal: BTreeMap<u8, (Signal, Instant)>,
    /// How many bars the phone itself makes of that, and by which of its models: that's the network's name.
    bars: BTreeMap<u8, (u8, String, Instant)>,
    wifi: Option<(i16, Instant)>,
    /// Percent, charging, on a cable or a charger.
    battery: Option<(u64, bool, bool, Instant)>,
    /// The name of its carrier's settings, by the number of the line.
    carriers: BTreeMap<u8, String>,
    /// The group code on its SIM (GID1, in hex): one for every brand that uses another carrier's network.
    brands: BTreeMap<u8, String>,
    /// The Focus that's on, or none. And until when that was sure: without a time it's sure now, since it
    /// was said while we listened, and we still do.
    focus: Option<(Option<Mode>, Option<Instant>)>,
    /// Which Focus it was when a notification was judged under this number, "" for none. So one that comes
    /// later says it again.
    modes: BTreeMap<String, Option<Mode>>,
    /// Who is listened to, by its pid.
    pids: BTreeMap<String, u32>,
    /// How much was read, for finding out what it costs: lines and bytes.
    read: BTreeMap<&'static str, (u64, u64)>,
}

impl Heard {
    /// `Computed base bars of 3 from model Mav5LTE` in the category `sig.1`, for the first line. The last
    /// one is what's on the screen.
    ///
    /// `QMI: Svc=0x03(NAS) Ind MsgId=0x0051 Sim=1 Bin=['01 48 00 80 ...']`. Every one comes a second time
    /// without the line's number.
    fn cellular(&mut self, category: &str, message: &str) {
        if let Some(line) = category.strip_prefix("sig.").and_then(|n| n.parse().ok()) {
            let bars = message
                .strip_prefix("Computed base bars of ")
                .and_then(|rest| rest.split_once(" from model "))
                .and_then(|(bars, model)| Some((bars.parse().ok()?, model.trim().to_string())));
            if let Some((bars, model)) = bars {
                self.bars.insert(line, (bars, model, Instant::now()));
            }
            return;
        }
        let heard = message
            .split_once("MsgId=0x0051 Sim=")
            .and_then(|(_, rest)| rest.split_once(" Bin=['"));
        let Some((Ok(line), bytes)) = heard.map(|(n, rest)| (n.parse(), rest)) else {
            return;
        };
        let bytes: Option<Vec<u8>> = bytes
            .split('\'')
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).ok())
            .collect();
        if let Some(signal) = bytes.and_then(|b| signal(&b)) {
            self.signal.insert(line, (signal, Instant::now()));
        }
    }

    /// `LQM-WiFi: WeightAvgLQM rssi=-37 snr=16 ...`
    fn wifi(&mut self, _: &str, message: &str) {
        let rssi = message
            .split_once("WeightAvgLQM rssi=")
            .and_then(|(_, rest)| rest.split_whitespace().next()?.parse().ok());
        if let Some(rssi) = rssi {
            self.wifi = Some((rssi, Instant::now()));
        }
    }

    /// `Sending modeIdentifier: com.apple.donotdisturb.mode.default, modeName:Do Not Disturb,
    /// symbolImageName: <private> to focusStatusDomainPublisher`, and `(null)` for both when it goes off.
    fn focus(&mut self, _: &str, message: &str) {
        let said = message
            .strip_prefix("Sending modeIdentifier: ")
            .filter(|rest| rest.ends_with("to focusStatusDomainPublisher"))
            .and_then(|rest| rest.split_once(", modeName:"))
            .and_then(|(id, rest)| Some((id, rest.rsplit_once(", symbolImageName:")?.0)));
        if let Some((id, name)) = said {
            let mode = (id != "(null)").then(|| (id.to_string(), name.trim().to_string()));
            self.focus = Some((mode, None));
        } else if message.starts_with(JUDGED) {
            let id = message
                .split_once("activeModeUUID: ")
                .and_then(|(_, rest)| rest.split([';', '>']).next())
                .filter(|id| *id != "(null)")
                .unwrap_or_default();
            match &self.focus {
                // No number while one is on, or the other way round, tells nothing.
                Some((mode, None)) if mode.is_none() == id.is_empty() => {
                    self.modes.insert(id.to_string(), mode.clone());
                }
                Some((_, None)) => {}
                _ => {
                    if let Some(mode) = self.modes.get(id) {
                        self.focus = Some((mode.clone(), None));
                    }
                }
            }
        }
    }

    /// When something was last heard of the lines.
    fn lines_at(&self) -> Option<Instant> {
        let numbers = self.signal.values().map(|(_, at)| *at);
        numbers.chain(self.bars.values().map(|(.., at)| *at)).max()
    }

    /// Every value with its age, but for a Focus that's sure now.
    fn json(&self, listening: bool) -> Value {
        let age = |at: &Instant| at.elapsed().as_millis() as u64;
        let mut slots: Vec<u8> = self
            .signal
            .keys()
            .chain(self.bars.keys())
            .chain(self.carriers.keys())
            .copied()
            .collect();
        slots.sort_unstable();
        slots.dedup();
        let lines: Vec<Value> = slots
            .into_iter()
            .map(|slot| {
                let signal = self.signal.get(&slot).map(|(s, at)| json!({
                    "lte": s.lte.map(|(rsrp, rsrq, snr)| json!({"rsrp": rsrp, "rsrq": rsrq, "snr": snr})),
                    "nr": s.nr.map(|(rsrp, snr)| json!({"rsrp": rsrp, "snr": snr})),
                    "age_ms": age(at),
                }));
                let bars = self.bars.get(&slot).map(|(bars, model, at)| {
                    json!({"bars": bars, "model": model, "age_ms": age(at)})
                });
                json!({
                    "slot": slot, "carrier": self.carriers.get(&slot), "brand": self.brands.get(&slot), "bars": bars, "signal": signal,
                })
            })
            .collect();
        json!({
            "listening": listening,
            "focus": self.focus.as_ref().map(|(mode, at)| json!({
                "id": mode.as_ref().map(|m| &m.0),
                "name": mode.as_ref().map(|m| &m.1),
                "age_ms": at.as_ref().map(age),
            })),
            "lines": lines,
            "wifi": self.wifi.map(|(rssi, at)| json!({"rssi": rssi, "age_ms": age(&at)})),
            "battery": self.battery.map(|(percent, charging, plugged, at)| {
                json!({"percent": percent, "charging": charging, "plugged": plugged, "age_ms": age(&at)})
            }),
            "read": self.read.iter().map(|(p, (lines, bytes))| {
                (p.to_string(), json!({"lines": lines, "bytes": bytes}))
            }).collect::<serde_json::Map<_, _>>(),
            "pids": self.pids,
        })
    }
}

/// The modem's own message about the signal (QMI NAS, 0x0051): one byte of type, two of length, and the
/// value, again and again. `None` if it isn't whole.
fn signal(message: &[u8]) -> Option<Signal> {
    let mut rest = message.get(QMI..)?;
    let mut signal = Signal::default();
    while !rest.is_empty() {
        let length = u16::from_le_bytes([*rest.get(1)?, *rest.get(2)?]) as usize;
        let value = rest.get(3..3 + length)?;
        let number = |at: usize| i16::from_le_bytes([value[at], value[at + 1]]);
        let some = |rsrp: i16| RSRP.contains(&rsrp);
        match (rest[0], length) {
            (0x14, 6) if some(number(2)) => {
                signal.lte = Some((number(2), value[1] as i8, f64::from(number(4)) / 10.0));
            }
            (0x17, 4) if some(number(0)) => {
                signal.nr = Some((number(0), f64::from(number(2)) / 10.0));
            }
            _ => {}
        }
        rest = &rest[3 + length..];
    }
    Some(signal)
}

/// How the phone begins to say whether a notification may make a sound.
const JUDGED: &str = "Event was resolved: ";

/// A text just came: when (Unix ms), and what the phone says about where it's from. Each is judged twice,
/// for the phone itself and for what's connected over Bluetooth, and only the first always is.
fn a_text(at: i64, message: &str) -> Option<Value> {
    let details = message.strip_prefix(JUDGED)?;
    let (judged, about) = details.split_at(details.find("eventDetails: ")?);
    let ours = judged.contains("'com.apple.usernotifications.pipeline'")
        && about.contains("bundleIdentifier: com.apple.MobileSMS;");
    ours.then(|| json!({"text": {"at": at, "line": about}}))
}

/// When a line of the log was written (Unix ms), its category and its text. Behind the header come the
/// program's path, the library's name, the text, the subsystem and the category, each with a zero at its
/// end. Not every line has the last two.
fn text(line: &[u8]) -> Option<(i64, &str, &str)> {
    let long = |at: usize| {
        let bytes = line.get(at..at + 4)?.try_into().ok()?;
        Some(i64::from(u32::from_le_bytes(bytes)))
    };
    let at = long(55)? * 1000 + long(63)? / 1000;
    let short = |at: usize| Some(u16::from_le_bytes([*line.get(at)?, *line.get(at + 1)?]) as usize);
    let (library, length, subsystem, category) =
        (short(107)?, short(109)?, short(117)?, short(121)?);
    let path = line.get(HEADER..)?.iter().position(|b| *b == 0)? + 1;
    let string = |start: usize, length: usize| {
        let bytes = line.get(start..(start + length).checked_sub(1)?)?;
        std::str::from_utf8(bytes).ok()
    };
    let start = HEADER + path + library;
    let category = string(start + length + subsystem, category).unwrap_or_default();
    Some((at, category, string(start, length)?))
}

/// Ask one of the phone's services something, in its own way: the length, then the question. `skip` bytes
/// come before the answer.
async fn ask(
    phone: &mut Idevice,
    question: plist::Value,
    skip: usize,
) -> Result<plist::Dictionary, IdeviceError> {
    let mut bytes = vec![0; 4];
    question.to_writer_xml(&mut bytes)?;
    let length = (bytes.len() as u32 - 4).to_be_bytes();
    bytes[..4].copy_from_slice(&length);
    let answer = async {
        phone.send_raw(&bytes).await?;
        phone.read_raw(skip).await?;
        let length = phone.read_raw(4).await?;
        let length = u32::from_be_bytes([length[0], length[1], length[2], length[3]]);
        phone.read_raw(size(length)?).await
    };
    let answer = timeout(ANSWER, answer)
        .await
        .unwrap_or_else(|_| no("no answer"))?;
    Ok(plist::from_bytes(&answer)?)
}

fn no<T>(why: &str) -> Result<T, IdeviceError> {
    Err(IdeviceError::UnexpectedResponse(why.into()))
}

fn size(said: u32) -> Result<usize, IdeviceError> {
    let said = said as usize;
    if said > BIGGEST {
        return no("an answer that long");
    }
    Ok(said)
}

fn question(parts: &[(&str, plist::Value)]) -> plist::Value {
    let parts = parts.iter().map(|(k, v)| (k.to_string(), v.clone()));
    plist::Value::Dictionary(parts.collect())
}

/// The battery and the carriers. The answer also has the numbers of the SIM cards in it, which go no
/// further than here.
async fn asked(phone: &mut Idevice, heard: &Mutex<Heard>) -> Result<(), IdeviceError> {
    let get = |what: &str, which: &str| {
        question(&[
            ("Label", "agent-iphone".into()),
            ("Request", "GetValue".into()),
            (what, which.into()),
        ])
    };
    let battery = ask(phone, get("Domain", "com.apple.mobile.battery"), 0).await?;
    if let Some(battery) = battery.get("Value").and_then(plist::Value::as_dictionary) {
        let is = |key: &str| {
            battery
                .get(key)
                .and_then(plist::Value::as_boolean)
                .unwrap_or(false)
        };
        let percent = battery
            .get("BatteryCurrentCapacity")
            .and_then(plist::Value::as_unsigned_integer);
        lock(heard).battery = percent.map(|p| {
            (
                p,
                is("BatteryIsCharging"),
                is("ExternalConnected"),
                Instant::now(),
            )
        });
    }
    let carriers = ask(phone, get("Key", "CarrierBundleInfoArray"), 0).await?;
    let carriers = carriers.get("Value").and_then(plist::Value::as_array);
    for carrier in carriers
        .into_iter()
        .flatten()
        .filter_map(plist::Value::as_dictionary)
    {
        let word = |key: &str| carrier.get(key).and_then(plist::Value::as_string);
        let slot = match word("Slot") {
            Some("kOne") => 1,
            Some("kTwo") => 2,
            _ => continue,
        };
        if let Some(name) = word("CFBundleIdentifier") {
            let name = name.strip_prefix("com.apple.").unwrap_or(name);
            lock(heard).carriers.insert(slot, name.to_string());
        }
        // As hex, or only as it is on the SIM.
        let on_sim = carrier.get("SIMGID1").and_then(plist::Value::as_data);
        let on_sim = on_sim.map(|code| code.iter().map(|b| format!("{b:02x}")).collect());
        if let Some(code) = word("GID1").map(str::to_string).or(on_sim) {
            lock(heard).brands.insert(slot, code);
        }
    }
    Ok(())
}

/// The pids of the processes that are listened to.
async fn pids(phone: &mut Idevice) -> Result<BTreeMap<String, u32>, IdeviceError> {
    let list = ask(phone, question(&[("Request", "PidList".into())]), 1).await?;
    let list = list.get("Payload").and_then(plist::Value::as_dictionary);
    let of = |(pid, about): (&String, &plist::Value)| {
        let name = about.as_dictionary()?.get("ProcessName")?.as_string()?;
        let wanted = [LINES, WIFI, FOCUS].iter().any(|s| s.process == name);
        wanted.then_some((name.to_string(), pid.parse().ok()?))
    };
    Ok(list.into_iter().flatten().filter_map(of).collect())
}

/// Whether the one that says the Focus and the texts is still the process that's listened to.
fn same(then: &BTreeMap<String, u32>, now: &BTreeMap<String, u32>) -> Result<(), IdeviceError> {
    match then.get(FOCUS.process) == now.get(FOCUS.process) {
        true => Ok(()),
        false => no("another process says the Focus now"),
    }
}

/// Listen to one process until it's `done`, or for as long as the phone lets us. That's asked after every
/// line, with when it was written and its text.
async fn follow(
    phone: &mut Idevice,
    pid: u32,
    source: &Source,
    heard: &Mutex<Heard>,
    mut done: impl FnMut(&Heard, i64, &str) -> bool,
) -> Result<(), IdeviceError> {
    let start = question(&[
        ("Request", "StartActivity".into()),
        ("Pid", pid.into()),
        ("MessageFilter", LOG.into()),
        ("StreamFlags", QUIET.into()),
    ]);
    let answer = ask(phone, start, 1).await?;
    if answer.get("Status").and_then(plist::Value::as_string) != Some("RequestSuccessful") {
        return no("the log didn't start");
    }
    loop {
        let head = phone.read_raw(5).await?;
        if head[0] != 2 {
            return no("not a line of the log");
        }
        let length = u32::from_le_bytes([head[1], head[2], head[3], head[4]]);
        let line = phone.read_raw(size(length)?).await?;
        let mut heard = lock(heard);
        let read = heard.read.entry(source.process).or_default();
        *read = (read.0 + 1, read.1 + line.len() as u64 + 5);
        if let Some((at, category, text)) = text(&line) {
            (source.hear)(&mut heard, category, text);
            if done(&heard, at, text) {
                return Ok(());
            }
        }
    }
}

/// Listening for the Focus. A change after this could be missed, so what's known is as old as its end.
struct Resting<'a>(&'a Mutex<Heard>);

impl Drop for Resting<'_> {
    fn drop(&mut self) {
        if let Some((_, until)) = &mut lock(self.0).focus {
            until.get_or_insert_with(Instant::now);
        }
    }
}

fn lock(heard: &Mutex<Heard>) -> MutexGuard<'_, Heard> {
    heard.lock().unwrap_or_else(PoisonError::into_inner)
}

/// All it takes to listen. The session, which has this, goes on with other things meanwhile.
#[derive(Clone)]
pub(crate) struct Door {
    pub tunnel: TunnelTransport,
    pub handshake: RsdHandshake,
    pub timeout: Duration,
}

impl Door {
    async fn log(&mut self) -> ProtocolResult<Idevice> {
        let log: OsTraceRelayClient = self
            .tunnel
            .connect_service_with_timeout(&mut self.handshake, self.timeout)
            .await?;
        Ok(log.idevice)
    }

    async fn ask(&mut self, heard: &Mutex<Heard>) -> ProtocolResult<()> {
        let mut lockdown: LockdownClient = self
            .tunnel
            .connect_service_with_timeout(&mut self.handshake, self.timeout)
            .await?;
        Ok(asked(&mut lockdown.idevice, heard).await?)
    }

    /// Listen to one of the two that always say something until it's `done`. One that says nothing has
    /// another pid by now, or the phone's log is stuck.
    async fn hear(
        &mut self,
        pid: Option<&u32>,
        source: &Source,
        heard: &Mutex<Heard>,
        done: impl FnMut(&Heard, i64, &str) -> bool,
    ) -> ProtocolResult<()> {
        // A device without it, like an iPad that has no lines.
        let Some(pid) = pid else {
            return std::future::pending().await;
        };
        let read = || lock(heard).read.get(source.process).map_or(0, |r| r.0);
        let before = read();
        let mut phone = self.log().await?;
        let silent = async {
            sleep(SILENT).await;
            if read() > before {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            ended = follow(&mut phone, *pid, source, heard, done) => Ok(ended?),
            () = silent => Ok(no("the log says nothing")?),
        }
    }

    /// Listen until the phone is gone, or its log says nothing where it always does.
    async fn listen(
        self,
        mut news: broadcast::Receiver<DarwinPushEvent>,
        heard: &Mutex<Heard>,
        look: &Notify,
        tell: impl Fn(Value),
    ) -> ProtocolResult<()> {
        let [mut one, mut two, mut three] = [self.clone(), self.clone(), self];
        // One that starts again gets another pid. Then this ends, and begins anew when somebody asks.
        let pids = pids(&mut one.log().await?).await?;
        lock(heard).pids.clone_from(&pids);
        sleep(APART).await;
        let (asks, mut asked) = watch::channel(Instant::now());

        let focus = async {
            let Some(pid) = pids.get(FOCUS.process) else {
                return Ok(no("nobody says the Focus")?);
            };
            let mut phone = one.log().await?;
            let _resting = Resting(heard);
            let mut told = lock(heard).focus.clone();
            let ended = follow(&mut phone, *pid, &FOCUS, heard, |h, at, line| {
                if h.focus != told {
                    told.clone_from(&h.focus);
                    tell(h.json(true));
                }
                if let Some(text) = a_text(at, line) {
                    tell(text);
                }
                false
            });
            Ok(ended.await?)
        };
        let lines = async {
            loop {
                let mut told = lock(heard).lines_at();
                let still = asked.clone();
                let nobody = |h: &Heard, _: i64, _: &str| {
                    let newest = h.lines_at();
                    if newest != told {
                        told = newest;
                        tell(h.json(true));
                    }
                    still.borrow().elapsed() > ASKED
                };
                two.hear(pids.get(LINES.process), &LINES, heard, nobody)
                    .await?;
                if asked.changed().await.is_err() {
                    return Ok(());
                }
            }
        };
        let rest = async {
            let mut looks = true;
            let mut checked = Instant::now();
            loop {
                if checked.elapsed() >= SAME {
                    checked = Instant::now();
                    same(&pids, &self::pids(&mut three.log().await?).await?)?;
                }
                three.ask(heard).await?;
                tell(lock(heard).json(true));
                if looks {
                    let began = Instant::now();
                    let said =
                        |h: &Heard, _: i64, _: &str| h.wifi.is_some_and(|(_, at)| at >= began);
                    let wifi = three.hear(pids.get(WIFI.process), &WIFI, heard, said);
                    if let Ok(ended) = timeout(LOOK + APART, wifi).await {
                        ended?;
                        tell(lock(heard).json(true));
                    }
                }
                looks = tokio::select! {
                    () = look.notified() => {
                        if asks.send(Instant::now()).is_err() {
                            return Ok(());
                        }
                        true
                    }
                    () = charger(&mut news) => false,
                    () = sleep(STILL_THERE) => false,
                };
            }
        };
        // None of them ends while the phone is there.
        tokio::select! {
            ended = focus => ended,
            ended = lines => ended,
            ended = rest => ended,
        }
    }
}

/// The phone was put on a charger or taken off it. It says so by itself.
async fn charger(news: &mut broadcast::Receiver<DarwinPushEvent>) {
    use broadcast::error::RecvError::Closed;
    loop {
        match news.recv().await {
            Ok(e) if e.notification.as_str() == DARWIN_NOTIFY_POWER_SOURCE => return,
            Err(Closed) => std::future::pending().await,
            _ => {}
        }
    }
}

/// Listening to the phone, or what was heard until it ended: when it's told to, with the session, or by
/// itself when it doesn't work any more.
#[derive(Default)]
pub(crate) struct Watch {
    heard: Arc<Mutex<Heard>>,
    look: Arc<Notify>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

impl Watch {
    fn on(&self) -> bool {
        self.task.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Begin to listen, or read again how strong everything is. One that ended by itself isn't begun
    /// again without this: whoever asks waits a while before that.
    pub fn look(&mut self, door: Door, news: broadcast::Receiver<DarwinPushEvent>, told: &Told) {
        if self.on() {
            return self.look.notify_one();
        }
        let (heard, look, told) = (self.heard.clone(), Arc::<Notify>::default(), told.clone());
        self.look = Arc::clone(&look);
        self.task = Some(tokio::spawn(async move {
            // It fails when nobody's there to hear it.
            let tell = |said: Value| drop(told.send(said));
            let ended = door.listen(news, &heard, &look, tell).await;
            // What went wrong never has a line of the log in it.
            let mut said = lock(&heard).json(false);
            said["ended"] = ended.err().map(|e| e.to_string()).into();
            tell(said);
        }));
    }

    /// What's known now.
    pub fn said(&self) -> Value {
        lock(&self.heard).json(self.on())
    }

    /// Hang up, and give the phone a moment to hear it.
    pub async fn end(&mut self) {
        if let Some(task) = self.task.take().filter(|t| !t.is_finished()) {
            task.abort();
            let _ = task.await;
            sleep(APART).await;
        }
    }
}

/// What a made-up phone says, in the phone's own words.
pub fn made_up() -> Value {
    let mut heard = Heard::default();
    heard.cellular("qmi", ONE);
    heard.cellular("qmi", TWO);
    heard.cellular("sig.1", "Computed base bars of 2 from model Mav5LTE");
    heard.cellular(
        "sig.2",
        "Computed base bars of 3 from model NewRadioSignalStrengthModel",
    );
    heard.wifi("", "LQM-WiFi: WeightAvgLQM rssi=-52 snr=30");
    heard.battery = Some((64, true, true, Instant::now()));
    heard.carriers = [(1, "Example_US".to_string()), (2, "Example_CA".to_string())].into();
    heard.focus("", ON);
    heard.json(true)
}

/// LTE at -114 dBm, and no 5G.
const ONE: &str = "QMI: Svc=0x03(NAS) Ind MsgId=0x0051 Sim=1 Bin=['01 1D 00 80 03 01 04 00 00 51 00 11 00 14 06 00 AC F2 8E FF 18 00 17 04 00 00 80 00 80']";
/// LTE at -98 dBm, and 5G at -101 beside it.
const TWO: &str = "QMI: Svc=0x03(NAS) Ind MsgId=0x0051 Sim=2 Bin=['01 1D 00 80 03 01 04 00 00 51 00 11 00 14 06 00 BA F5 9E FF 78 00 17 04 00 9B FF 5A 00']";

const ON: &str = "Sending modeIdentifier: com.apple.donotdisturb.mode.default, modeName:Do Not Disturb, symbolImageName: <private> to focusStatusDomainPublisher";

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    use super::*;

    #[test]
    fn the_modems_message_gives_both_radios_and_none_where_there_is_none() {
        let mut heard = Heard::default();
        heard.cellular("qmi", ONE);
        heard.cellular("qmi", TWO);
        let of = |n| heard.signal[&n].0;
        assert_eq!(
            of(1),
            Signal {
                lte: Some((-114, -14, 2.4)),
                nr: None
            }
        );
        assert_eq!(
            of(2),
            Signal {
                lte: Some((-98, -11, 12.0)),
                nr: Some((-101, 9.0))
            }
        );
        // LTE isn't there yet: 0 dBm would be all the bars.
        heard.cellular("qmi", &ONE.replace("8E FF", "00 00"));
        assert_eq!(heard.signal[&1].0, Signal::default());
        // The same without a line's number, another message, and ones that are cut off or no numbers.
        let mut nothing = Heard::default();
        for m in [
            &ONE.replace("Sim=1 ", ""),
            &ONE.replace("0x0051", "0x0024"),
            &ONE.replace(" 00 80 00 80'", "'"),
            &ONE.replace("AC F2", "zz F2"),
            "Sim=1",
            "",
        ] {
            nothing.cellular("qmi", m);
        }
        assert!(nothing.signal.is_empty());
    }

    #[test]
    fn the_bars_are_the_phones_own_and_the_last_ones_count() {
        let mut heard = Heard::default();
        for (category, m) in [
            (
                "sig.1",
                "Computed base bars of 3 from model NewRadioSignalStrengthModel",
            ),
            ("sig.1", "Computed base bars of 2 from model Mav5LTE"),
            ("sig.2", "Computed base bars of 1 from model Mav5LTE"),
            // Not about what's on the screen, or no number.
            ("sig.mav5.1", "Computed base bars of 4 from model Mav5LTE"),
            ("sig.mav5.2", "bars changed! old bars 2, new bars 4"),
            ("sig.1", "Using inputs for current RAT (kRatNR)"),
            ("sig.1", "Computed base bars of -1 from model Mav5LTE"),
            ("qmi", "Computed base bars of 4 from model Mav5LTE"),
        ] {
            heard.cellular(category, m);
        }
        let said = heard.json(true);
        let of = |n: usize| {
            (
                &said["lines"][n]["bars"]["bars"],
                &said["lines"][n]["bars"]["model"],
            )
        };
        assert_eq!(of(0), (&2.into(), &"Mav5LTE".into()));
        assert_eq!(of(1), (&1.into(), &"Mav5LTE".into()));
    }

    #[test]
    fn both_the_numbers_and_the_bars_are_news() {
        let mut heard = Heard::default();
        let mut news = |category: &str, m: &str| {
            let before = heard.lines_at();
            std::thread::sleep(Duration::from_millis(2));
            heard.cellular(category, m);
            heard.lines_at() != before
        };
        assert!(news("qmi", ONE));
        assert!(news("sig.2", "Computed base bars of 0 from model Mav5LTE"));
        // The same again: that it's still so.
        assert!(news("qmi", ONE));
        assert!(!news("qmi", "something else"));
        heard.wifi("", "LQM-WiFi: WeightAvgLQM rssi=-37 snr=16");
        assert_eq!(heard.lines_at(), Some(heard.signal[&1].1));
    }

    #[test]
    fn wifi_is_only_its_strength() {
        let mut heard = Heard::default();
        heard.wifi("", "LQM-WiFi: other rssi=-20");
        assert_eq!(heard.wifi, None);
        heard.wifi("", "LQM-WiFi: WeightAvgLQM rssi=-37 snr=16 more");
        assert_eq!(heard.wifi.map(|w| w.0), Some(-37));
    }

    #[test]
    fn a_focus_has_its_name_and_none_is_known_only_once_its_said() {
        let mut heard = Heard::default();
        for m in [
            "Sending modeIdentifier: x, modeName:y, symbolImageName: z to someoneElse",
            "Handling state update: com.apple.donotdisturb.mode.default; previous: (null)",
        ] {
            heard.focus("", m);
        }
        assert!(heard.json(true)["focus"].is_null());
        heard.focus("", ON);
        let said = heard.json(true);
        assert_eq!(said["focus"]["name"], "Do Not Disturb");
        assert_eq!(said["focus"]["id"], "com.apple.donotdisturb.mode.default");
        // The owner names their own.
        heard.focus("", &ON.replace("Do Not Disturb", "Work, and more"));
        assert_eq!(heard.json(true)["focus"]["name"], "Work, and more");
        heard.focus("", "Sending modeIdentifier: (null), modeName:(null), symbolImageName: (null) to focusStatusDomainPublisher");
        let off = &heard.json(true)["focus"];
        assert!(off.is_object() && off["id"].is_null() && off["name"].is_null());
    }

    #[test]
    fn a_focus_is_sure_only_while_its_listened_to() {
        let heard = Mutex::new(Heard::default());
        drop(Resting(&heard));
        assert!(lock(&heard).focus.is_none());
        let until = || lock(&heard).focus.as_ref().unwrap().1;
        let resting = Resting(&heard);
        lock(&heard).focus("", ON);
        assert_eq!(until(), None);
        drop(resting);
        let first = until().unwrap();
        // It may have changed in between, and listening again doesn't say.
        let resting = Resting(&heard);
        assert_eq!(until(), Some(first));
        drop(resting);
        assert_eq!(until(), Some(first));
        lock(&heard).focus("", ON);
        assert!(lock(&heard).json(true)["focus"]["age_ms"].is_null());
    }

    /// How the phone judges a notification: for whom, under which Focus, and of which app.
    fn judged(client: &str, focus: &str, app: &str) -> String {
        format!(
            "Event was resolved: resolution=<DNDSEventBehaviorResolution: 0x1; UUID: A1; clientIdentifier: \
             'com.apple.{client}'; outcome: suppressed; eventBehavior: <DNDClientEventBehavior: 0x2; \
             {focus}eventDetails: <DNDClientEventDetails: 0x3; identifier: 'B2'; bundleIdentifier: {app}; \
             type: Group-Message; sender: <DNDContactHandle: 0x4; type: phone; value: 00000000000000da;>; \
             threadIdentifier: 00000000000c4e3a;>>>"
        )
    }

    #[test]
    fn each_text_is_passed_on_once_and_nothing_else() {
        let (phone, texts) = ("usernotifications.pipeline", "com.apple.MobileSMS");
        let said = a_text(5, &judged(phone, "", texts)).unwrap();
        assert_eq!(said["text"]["at"], 5);
        let line = said["text"]["line"].as_str().unwrap();
        assert!(line.starts_with("eventDetails: <DNDClientEventDetails: "));
        assert!(line.contains("threadIdentifier: 00000000000c4e3a;"));
        for other in [
            judged("BTLEServer.ANCS", "", texts),
            judged(phone, "", "com.example.App"),
            judged(phone, "", texts).replace("Event was", "Something else"),
            JUDGED.to_string(),
        ] {
            assert_eq!(a_text(5, &other), None);
        }
    }

    #[test]
    fn a_notification_says_again_which_focus_is_on() {
        let event = |focus: &str| judged("BTLEServer.ANCS", focus, "com.example.App");
        let (on, other) = (event("activeModeUUID: C3; "), event("activeModeUUID: D4; "));
        let (none, missing) = (event("activeModeUUID: (null); "), event(""));
        let off = ON.replace("com.apple.donotdisturb.mode.default", "(null)");
        let mut heard = Heard::default();
        // A look: from now on it could have changed.
        let look = |h: &mut Heard| h.focus.as_mut().unwrap().1 = Some(Instant::now());
        let sure = |h: &Heard| h.focus.as_ref().is_some_and(|f| f.1.is_none());
        // Nothing was ever said, so they say nothing either.
        for m in [&on, &none, &missing] {
            heard.focus("", m);
        }
        assert!(heard.focus.is_none());
        heard.focus("", ON);
        for m in [&on, &none, &missing] {
            heard.focus("", m);
        }
        look(&mut heard);
        for m in [&other, &none, &missing] {
            heard.focus("", m);
            assert!(!sure(&heard));
        }
        heard.focus("", &on);
        assert!(sure(&heard) && heard.json(true)["focus"]["name"] == "Do Not Disturb");
        // It went off, and that has to be said once too.
        heard.focus("", &off);
        heard.focus("", &missing);
        look(&mut heard);
        heard.focus("", &on);
        assert!(sure(&heard) && !heard.json(true)["focus"]["id"].is_null());
        look(&mut heard);
        heard.focus("", &none);
        assert!(sure(&heard) && heard.json(true)["focus"]["id"].is_null());
    }

    fn line(category: &str, message: &str) -> Vec<u8> {
        let (path, library, subsystem) = ("/made/up/Program\0", "Library\0", "com.example\0");
        let mut line = vec![0; HEADER];
        for (at, length) in [
            (107, library.len()),
            (109, message.len() + 1),
            (117, subsystem.len()),
            (121, category.len() + 1),
        ] {
            line[at..at + 2].copy_from_slice(&(length as u16).to_le_bytes());
        }
        line[55..59].copy_from_slice(&1_800_000_000u32.to_le_bytes());
        line[63..67].copy_from_slice(&123_456u32.to_le_bytes());
        line.extend(
            [path, library, message, "\0", subsystem, category, "\0"]
                .concat()
                .bytes(),
        );
        line
    }

    #[test]
    fn a_line_that_is_cut_off_or_lies_about_its_length_is_no_text() {
        let whole = line("sig.1", "hello");
        let at = 1_800_000_000_123;
        assert_eq!(text(&whole), Some((at, "sig.1", "hello")));
        // Not every one has a category.
        let mut plain = whole.clone();
        plain[121] = 0;
        assert_eq!(text(&plain), Some((at, "", "hello")));
        for cut in 0..HEADER + 26 {
            assert_eq!(text(&whole[..cut]), None);
        }
        let mut lies = whole;
        lies[109] = 255;
        assert_eq!(text(&lies), None);
        lies[109] = 0;
        assert_eq!(text(&lies), None);
    }

    /// The phone's side of [`ask`]: what it was asked, and its answer.
    async fn answer(
        phone: &mut DuplexStream,
        first: &[u8],
        answer: plist::Value,
    ) -> plist::Dictionary {
        let length = phone.read_u32().await.unwrap();
        let mut asked = vec![0; length as usize];
        phone.read_exact(&mut asked).await.unwrap();
        let mut bytes = Vec::new();
        answer.to_writer_xml(&mut bytes).unwrap();
        phone.write_all(first).await.unwrap();
        phone.write_u32(bytes.len() as u32).await.unwrap();
        phone.write_all(&bytes).await.unwrap();
        plist::from_bytes(&asked).unwrap()
    }

    fn wire() -> (Idevice, DuplexStream) {
        let (ours, phone) = tokio::io::duplex(64 * 1024);
        (Idevice::new(Box::new(ours), "test"), phone)
    }

    #[tokio::test]
    async fn one_process_is_followed_until_enough_was_heard() {
        let (mut ours, mut phone) = wire();
        let heard = Mutex::default();
        let there = async {
            let ok = question(&[("Status", "RequestSuccessful".into())]);
            let asked = answer(&mut phone, &[1], ok).await;
            assert_eq!(asked["Pid"].as_unsigned_integer(), Some(77));
            for (category, m) in [
                ("sig.1", "something private"),
                ("qmi", ONE),
                ("sig.1", "Computed base bars of 2 from model Mav5LTE"),
                ("sig.2", "Computed base bars of 3 from model Mav5LTE"),
                ("sig.2", "Computed base bars of 1 from model Mav5LTE"),
            ] {
                let line = line(category, m);
                phone.write_all(&[2]).await.unwrap();
                phone
                    .write_all(&(line.len() as u32).to_le_bytes())
                    .await
                    .unwrap();
                phone.write_all(&line).await.unwrap();
            }
        };
        // Both lines are there, so it's done although the phone goes on.
        let both = |h: &Heard, _: i64, _: &str| h.bars.len() == 2;
        let (ended, ()) = tokio::join!(follow(&mut ours, 77, &LINES, &heard, both), there);
        ended.unwrap();
        let said = lock(&heard).json(false);
        assert_eq!(said["lines"][0]["signal"]["lte"]["rsrp"], -114);
        assert_eq!(said["lines"][1]["bars"]["bars"], 3);
        assert_eq!(said["read"]["CommCenter"]["lines"], 4);
        assert!(!said.to_string().contains("private"));
        // And nothing hangs when it's gone.
        drop(phone);
        assert!(
            follow(&mut ours, 77, &FOCUS, &heard, |_, _, _| false)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_phone_that_says_nothing_is_not_waited_for() {
        let (mut ours, _phone) = wire();
        assert!(pids(&mut ours).await.is_err());
    }

    #[tokio::test]
    async fn only_the_charger_makes_it_ask_for_the_battery() {
        let phone = crate::DarwinPushEngine::new();
        let mut news = phone.subscribe();
        for (what, asks) in [
            (crate::push_engine::DARWIN_NOTIFY_LOCKSTATE, false),
            (DARWIN_NOTIFY_POWER_SOURCE, true),
        ] {
            phone.ingest_notification(what, None).await;
            let told = timeout(Duration::from_millis(50), charger(&mut news)).await;
            assert_eq!(told.is_ok(), asks);
        }
        // It doesn't spin when the phone is gone.
        drop(phone);
        let told = timeout(Duration::from_millis(50), charger(&mut news)).await;
        assert!(told.is_err());
    }

    #[tokio::test]
    async fn only_the_pids_of_ours_are_kept() {
        let of = |focus, wifi| {
            BTreeMap::from([
                (FOCUS.process.to_string(), focus),
                (WIFI.process.to_string(), wifi),
            ])
        };
        assert!(same(&of(70, 80), &of(70, 81)).is_ok());
        // The phone started it again: nobody is heard any more.
        assert!(same(&of(70, 80), &of(71, 80)).is_err());
        let (mut ours, mut phone) = wire();
        let named = |name: &str| question(&[("ProcessName", name.into())]);
        let list = question(&[
            ("77", named("CommCenter")),
            ("78", named("wifid")),
            ("79", named("Example")),
        ]);
        let there = answer(&mut phone, &[1], question(&[("Payload", list)]));
        let (pids, _) = tokio::join!(pids(&mut ours), there);
        let want = [("CommCenter".to_string(), 77), ("wifid".to_string(), 78)];
        assert_eq!(pids.unwrap(), want.into());
    }

    #[tokio::test]
    async fn the_battery_and_whose_lines_they_are_and_nothing_else_of_the_sim() {
        let (mut ours, mut phone) = wire();
        let heard = Mutex::default();
        let there = async {
            let battery = question(&[
                ("BatteryCurrentCapacity", 27u64.into()),
                ("BatteryIsCharging", false.into()),
                ("ExternalConnected", true.into()),
            ]);
            answer(&mut phone, &[], question(&[("Value", battery)])).await;
            let sim = |slot: &str, name: &str| {
                question(&[
                    ("Slot", slot.into()),
                    ("CFBundleIdentifier", name.into()),
                    ("IntegratedCircuitCardIdentity", "5550100".into()),
                ])
            };
            let mut sims = vec![
                sim("kTwo", "com.apple.Example_CA"),
                sim("kOne", "com.apple.Example_US"),
                sim("kTwo", "com.apple.Example_CA"),
            ];
            let mut with = |n: usize, key: &str, code: plist::Value| {
                sims[n]
                    .as_dictionary_mut()
                    .unwrap()
                    .insert(key.into(), code);
            };
            with(0, "GID1", "ffff".into());
            with(1, "SIMGID1", plist::Value::Data(vec![0x0a, 0xff]));
            with(2, "GID1", "ab12ffff".into());
            answer(
                &mut phone,
                &[],
                question(&[("Value", plist::Value::Array(sims))]),
            )
            .await;
        };
        let (done, ()) = tokio::join!(asked(&mut ours, &heard), there);
        done.unwrap();
        let said = lock(&heard).json(false);
        assert_eq!(said["battery"]["percent"], 27);
        assert_eq!(
            (&said["battery"]["charging"], &said["battery"]["plugged"]),
            (&false.into(), &true.into())
        );
        assert_eq!(said["lines"][0]["carrier"], "Example_US");
        assert_eq!(said["lines"][1]["carrier"], "Example_CA");
        assert_eq!(said["lines"][0]["brand"], "0aff");
        assert_eq!(said["lines"][1]["brand"], "ab12ffff");
        assert!(!said.to_string().contains("5550100"));
    }
}
