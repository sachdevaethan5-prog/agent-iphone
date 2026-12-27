// SPDX-License-Identifier: MIT
// Copyright (c) 2026 HyunSeob (adapted from HyunSeob/iphone-cli; remains under the MIT License)
//
// Changed on 2026-12-24 by sachdevaethan5-prog, from agent-iphone 0.4.31: quick reads after a drag
// and reads by snapshot, both behind AGENT_IPHONE_QUICK_AX=1, scrolling a list by a page, an empty
// screen is never taken from the cache, and pictures don't make a reading older for the check before
// a touch. Those changes are under the AGPL-3.0-only, like `quick_read.rs` and `snapshot_read.rs`.

//! Live subscription to the iPhone's accessibility tree over `remoteAXService` (DTX).
//!
//! Connects directly to `com.apple.accessibility.axAuditDaemon.remoteAXService`
//! on the active RSD tunnel and exchanges raw DTX `Message` frames (skipping the
//! capability handshake that hangs on `axauditd`), mirroring `src/agent_iphone/remote_ax.py`
//! and `HyunSeob/iphone-cli`'s `src/device/ax.rs` (MIT).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use idevice::dvt::message::{Aux, AuxValue, Message, MessageHeader, PayloadHeader};
use idevice::provider::RsdProvider;
use idevice::rsd::RsdHandshake;
use tokio::io::{AsyncWriteExt, WriteHalf};
use tokio::sync::{Mutex, Notify};
use tracing::{debug, warn};

use crate::ax_archive::KaValue;
use crate::ax_tree::{self, AxAction, AxAnswer, AxPayload, AxScreen, Dump, DumpKind, ObjKey};
use crate::error::{ProtocolError, ProtocolResult};
use crate::quick_read::{
    self, ANOTHER_APP, Answers, FRONT, HIDDEN, KEYBOARD, Question, QuickRead, Rounds, TOO_MUCH,
    TURNED, Why,
};
use crate::snapshot_read::{
    self, BUNDLE_ID, HOME_SCREEN, List, NO_SNAPSHOT, NOT_IN_IT, SNAPSHOT, SnapshotRead,
};

/// Where the time goes and why a whole look was needed, with `RUST_LOG=off,agent_iphone_timing=debug`
/// or in the file `AGENT_IPHONE_TIMING_FILE` names. Never what's on the screen.
pub const TIMING: &str = "agent_iphone_timing";

pub const REMOTE_AX_SERVICE: &str = "com.apple.accessibility.axAuditDaemon.remoteAXService";
const SELECTOR_SUBSCRIBE: &str = "clientNeedsAccessibility:";
const SELECTOR_PUSH: &str = "processDataFromRemoteDevice:";
const SELECTOR_ASK: &str = "processDataFromHost:";

/// Post-dump quiescence window before accepting a fresh `InitialDump` so a burst of
/// back-to-back animation frames can supersede it without imposing a 700ms fixed floor.
pub const POST_DUMP_QUIESCENCE: Duration = Duration::from_millis(100);
/// Minimum settle window after a fresh request (kept exported for backwards compatibility).
pub const ANSWER_AT_LEAST: Duration = POST_DUMP_QUIESCENCE;
/// Wait before re-requesting a dump if silent.
pub const ASK_AGAIN: Duration = Duration::from_millis(6500);
/// Overall reading timeout.
pub const READ_TIMEOUT: Duration = Duration::from_secs(14);
/// Capped wait for the second pass (`additional` dump with identifiers/hints) when needed.
pub const SECOND_PASS_WAIT: Duration = Duration::from_millis(800);
/// How old the last whole dump may be for a quick read. Each one has the proof that the drag moved
/// the app it asks, and that this app is in front, so this only limits what nobody thought of.
const QUICK_TRUST: Duration = Duration::from_secs(30);
/// The same on a phone that doesn't say which app is in front.
const QUICK_TRUST_UNPROVEN: Duration = Duration::from_secs(10);
/// How long a quick read may take before a whole dump is asked for instead.
// The made-up phone shares this computer with every other test, so there it gets longer.
const QUICK_WAIT: Duration = Duration::from_millis(if cfg!(test) { 2000 } else { 700 });
/// How old the last whole dump may be for a read by snapshot. That asks for the same list as a whole
/// one, so this only limits what nobody thought of.
const SNAPSHOT_TRUST: Duration = Duration::from_secs(300);
/// How long a read by snapshot may take before a whole dump is asked for instead.
const SNAPSHOT_WAIT: Duration = Duration::from_millis(if cfg!(test) { 3000 } else { 1500 });
/// A snapshot is one answer, and a full screen's can take this long.
const SNAPSHOT_RETRY: Duration = Duration::from_millis(700);
/// This many in a row without a usable one, and no more are tried on this connection.
const SNAPSHOT_TRIES: u32 = 2;
/// How long an app may take to say its own name before the phone's list of processes is asked.
const NAME_WAIT: Duration = Duration::from_millis(400);
/// How long a page has to start moving. The first movement came after 170 ms at the latest.
const PAGE_WAIT: Duration = Duration::from_millis(500);
/// How old the look may be that a page is compared with.
const PAGE_AGE: Duration = Duration::from_secs(3);
/// How long the check before a touch waits to hear whether the app is still there.
const STILL_THERE_WAIT: Duration = Duration::from_millis(if cfg!(test) { 2000 } else { 300 });
/// Nothing came in for this long, so what's still missing is asked once more.
const QUICK_RETRY: Duration = Duration::from_millis(200);
/// This many in a row with answers missing, and none is tried for [`QUICK_REST`].
const QUICK_TRIES: u32 = 3;
/// Also how long an answer can be late.
const QUICK_REST: Duration = Duration::from_secs(10);
/// Default cached reading reuse age.
pub const REUSE_MAX_AGE: Duration = Duration::from_millis(1500);

/// Options controlling [`RemoteAxConnection::read_dump_with_options`] and
/// [`RemoteAxConnection::read_screen_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxReadOptions {
    pub max_age: Option<Duration>,
    pub full: bool,
    /// When `true`, return immediately after `InitialDump` without waiting for `Additional` pass.
    pub initial_dump_only: bool,
    pub include_offscreen: bool,
    pub raw: bool,
    /// The time that pictures took since the last reading doesn't count for `max_age`, if the app is
    /// still in front and as it was.
    pub but_pictures: bool,
    pub timeout: Duration,
}

impl Default for AxReadOptions {
    fn default() -> Self {
        Self {
            max_age: Some(REUSE_MAX_AGE),
            full: true,
            initial_dump_only: false,
            include_offscreen: false,
            raw: false,
            but_pictures: false,
            timeout: READ_TIMEOUT,
        }
    }
}

impl AxReadOptions {
    /// Fast `InitialDump`-only preset (skips the 2.5s `Additional` attribute walk).
    pub const fn fast_initial_dump(timeout: Duration) -> Self {
        Self {
            max_age: None,
            full: false,
            initial_dump_only: true,
            include_offscreen: false,
            raw: false,
            but_pictures: false,
            timeout,
        }
    }
}

/// What [`RemoteAxConnection::scroll_page`] did.
#[derive(Debug, Clone)]
pub struct PageScroll {
    pub seq: u64,
    pub screen: AxScreen,
    /// How far the texts moved, in points, more than zero in the direction that was asked for.
    /// `None` if none of those from before is still there, so something may have been skipped.
    pub moved: Option<f64>,
    /// Two pages moved nothing.
    pub at_end: bool,
}

#[derive(Default)]
struct AxState {
    seq: u64,
    initial: Option<Arc<Dump>>,
    initial_at: Option<Instant>,
    /// When the last whole dump came in, unless something other than a drag was done since.
    whole_at: Option<Instant>,
    /// What the last read gave, whole or quick, unless something other than a drag was done since.
    read: Option<(Arc<Dump>, Instant)>,
    /// There was a drag since that read.
    dragged: bool,
    /// How long pictures took since that read.
    pictures: Duration,
    /// What a quick read is asking, with the answers so far.
    open: HashMap<Question, Open>,
    /// When it last asked or got an answer.
    heard_at: Option<Instant>,
    /// How many answers to each question are still to come, from every time it was asked, and since
    /// when there's been one. They only say which element they're about.
    due: HashMap<Question, (u32, Instant)>,
    /// How many quick reads in a row had answers missing, and until when that's enough.
    silent: u32,
    rest_until: Option<Instant>,
    /// What made a quick read give up with [`HIDDEN`]. The whole dump that follows shows whether
    /// it would have been in there.
    hidden: Vec<ObjKey>,
    /// Whether the phone says which app is in front, once that's known.
    says_front: Option<bool>,
    /// The apps whose whole dumps leave such things out, so a quick read of them can too.
    leaves_out: Option<Vec<ObjKey>>,
    /// Whether this app is the home screen, once it was asked.
    home: Option<(ObjKey, bool)>,
    /// How many reads in a row got no snapshot, or one without everything in it.
    no_snapshot: u32,
    /// The list most of the texts are in, if `read` was by snapshot.
    list: Option<Arc<List>>,
    mutated_at: Option<Instant>,
    asked_at: Option<Instant>,
    answer_due: bool,
    unparsed: u64,
    empty: u64,
    full_seq: u64,
    full: Option<Arc<Dump>>,
    answers: VecDeque<(Instant, AxAnswer)>,
}

/// A question that's being asked.
struct Open {
    answer: Option<KaValue>,
    /// So many answers to it from before have to come in first.
    late: u32,
}

impl AxState {
    /// The reading a quick one can go by, or why there's none.
    fn quick_after(&self, now: Instant) -> Result<Arc<Dump>, Why> {
        let (Some((last, _)), Some(whole_at), Some(whole)) =
            (&self.read, self.whole_at, &self.initial)
        else {
            return Err("nothing read since the last action");
        };
        if !self.dragged {
            return Err("no drag since the last reading");
        }
        let trust = match self.asks_front(last) {
            true => QUICK_TRUST,
            false => QUICK_TRUST_UNPROVEN,
        };
        if now.saturating_duration_since(whole_at) > trust {
            return Err("the last whole one is too old");
        }
        // The phone also sends whole dumps by itself.
        if whole.applications != last.applications {
            return Err("another app");
        }
        if self.rest_until.is_some_and(|until| now < until) {
            return Err("too many questions without an answer");
        }
        Ok(Arc::clone(last))
    }

    /// The reading a snapshot can go by, or why there's none.
    fn snapshot_after(&self, now: Instant) -> Result<Arc<Dump>, Why> {
        let (Some(whole), Some(at)) = (&self.initial, self.initial_at) else {
            return Err("nothing read yet");
        };
        let last = self.read.as_ref().map_or(whole, |(last, _)| last);
        if whole.applications != last.applications {
            return Err("another app");
        }
        if now.saturating_duration_since(at) > SNAPSHOT_TRUST {
            return Err("the last whole one is too old");
        }
        if self.no_snapshot >= SNAPSHOT_TRIES {
            return Err("snapshots don't work here");
        }
        if !self.asks_front(last) {
            return Err("it doesn't say which app is in front");
        }
        if self.rest_until.is_some_and(|until| now < until) {
            return Err("too many questions without an answer");
        }
        if self.home == Some((last.applications[0], true)) {
            return Err(HOME_SCREEN);
        }
        Ok(Arc::clone(last))
    }

    /// The last reading, if it's older than `limit` only because of the pictures taken since.
    fn before_pictures(&self, now: Instant, limit: Duration) -> Option<(u64, Arc<Dump>)> {
        let (last, at) = self.read.as_ref()?;
        let age = now.saturating_duration_since(*at);
        let good = !self.dragged
            && age <= QUICK_TRUST_UNPROVEN
            && age.saturating_sub(self.pictures) <= limit
            && self.asks_front(last)
            && self.initial.as_ref()?.applications == last.applications
            && shows_something(last);
        good.then(|| (self.seq, Arc::clone(last)))
    }

    /// Which app is in front is one answer, so with two of them it proves nothing about the other.
    fn asks_front(&self, last: &Dump) -> bool {
        self.says_front != Some(false) && last.applications.len() == 1
    }

    /// A reading that began at `started` has this, and is the last one now.
    fn has_read(
        &mut self,
        dump: Dump,
        list: Option<List>,
        started: Instant,
    ) -> Result<(u64, Arc<Dump>), Why> {
        let whole = self.initial.as_ref();
        if whole.is_none_or(|whole| whole.applications != dump.applications) {
            return Err("another app");
        }
        let dump = Arc::new(dump);
        self.seq += 1;
        self.read = Some((Arc::clone(&dump), started));
        self.list = list.map(Arc::new);
        self.dragged = false;
        self.pictures = Duration::ZERO;
        Ok((self.seq, dump))
    }

    /// The question this answers. The one about the app in front has no element in it.
    fn question(&self, answer: &AxAnswer) -> Option<Question> {
        let front = answer.request == ax_tree::REQUEST_APPLICATION
            || (answer.key.is_none() && ObjKey::from_ka(&answer.value).is_some());
        match front {
            true => self.due.keys().find(|q| q.1 == FRONT).copied(),
            false => answer.key.map(|k| (k, answer.attribute)),
        }
    }

    /// These are being asked now, for the first time in this round or `again`.
    fn asking(&mut self, questions: &[Question], again: bool, now: Instant) {
        self.heard_at = Some(now);
        if !again {
            self.due.retain(|_, (_, since)| now < *since + QUICK_REST);
            let late = |q| self.due.get(q).map_or(0, |due| due.0);
            let open = |q| {
                let (answer, late) = (None, late(q));
                (*q, Open { answer, late })
            };
            self.open = questions.iter().map(open).collect();
        }
        for q in questions {
            self.due.entry(*q).or_insert((0, now)).0 += 1;
        }
    }

    /// Keep an answer a quick read asked for. Any other comes back. The phone answers the same
    /// question in the order it was asked, so one from before a drag is never taken for a newer one.
    fn answer_open(&mut self, answer: AxAnswer) -> Option<AxAnswer> {
        let question = self.question(&answer);
        let Some((q, due)) = question.and_then(|q| Some((q, self.due.get_mut(&q)?))) else {
            return Some(answer);
        };
        due.0 -= 1;
        if due.0 == 0 {
            self.due.remove(&q);
        }
        self.heard_at = Some(Instant::now());
        match self.open.get_mut(&q) {
            Some(open) if open.late > 0 => open.late -= 1,
            Some(open) => open.answer = open.answer.take().or(Some(answer.value)),
            None => {}
        }
        None
    }

    fn missing(&self) -> Vec<Question> {
        let open = self.open.iter().filter(|(_, o)| o.answer.is_none());
        open.map(|(q, _)| *q).collect()
    }

    /// A quick read ends here, with these answers missing.
    fn unanswered(&mut self, missing: &[Question], now: Instant) -> Why {
        self.open.clear();
        if self.says_front.is_none() && matches!(missing, [(_, FRONT)]) {
            // It has answered everything else. The next one goes by the shorter limit instead.
            self.says_front = Some(false);
            return "it doesn't say which app is in front";
        }
        self.silent += 1;
        if self.silent >= QUICK_TRIES {
            self.rest_until = Some(now + QUICK_REST);
        }
        "not every question was answered"
    }
}

/// One live DTX connection to `remoteAXService` and its background reader task.
pub struct RemoteAxConnection {
    writer: Arc<Mutex<WriteHalf<Box<dyn idevice::ReadWrite>>>>,
    state: Arc<Mutex<AxState>>,
    notify: Arc<Notify>,
    closed: Arc<AtomicBool>,
    next_id: AtomicU32,
    opened: Instant,
    /// `AGENT_IPHONE_QUICK_AX=1`
    quick: bool,
    /// The same, unless `AGENT_IPHONE_SNAPSHOTS=0`.
    snapshots: bool,
    reader_task: tokio::task::JoinHandle<()>,
}

impl RemoteAxConnection {
    /// Open `remoteAXService` on the given RSD handshake + provider and subscribe immediately.
    pub async fn open(
        handshake: &RsdHandshake,
        provider: &mut impl RsdProvider,
        timeout: Duration,
    ) -> ProtocolResult<Self> {
        let svc = handshake.services.get(REMOTE_AX_SERVICE).ok_or_else(|| {
            ProtocolError::AxUnavailable(format!(
                "The phone does not advertise {REMOTE_AX_SERVICE}. Enable Developer Mode and mount the Developer Disk Image."
            ))
        })?;
        let port = svc.port;

        let stream = tokio::time::timeout(timeout, provider.connect_to_service_port(port))
            .await
            .map_err(|_| {
                ProtocolError::AxTimeout(format!(
                    "Timed out connecting to {REMOTE_AX_SERVICE} on port {port}"
                ))
            })?
            .map_err(|e| ProtocolError::AxUnavailable(e.to_string()))?;

        let (mut reader, writer) = tokio::io::split(stream);
        let writer = Arc::new(Mutex::new(writer));
        let state = Arc::new(Mutex::new(AxState::default()));
        let notify = Arc::new(Notify::new());
        let closed = Arc::new(AtomicBool::new(false));

        let state_bg = Arc::clone(&state);
        let notify_bg = Arc::clone(&notify);
        let closed_bg = Arc::clone(&closed);

        let reader_task = tokio::spawn(async move {
            loop {
                match Message::from_reader(&mut reader).await {
                    Ok(msg) => {
                        let selector = msg
                            .data
                            .as_ref()
                            .and_then(plist::Value::as_string)
                            .unwrap_or("");
                        if selector == SELECTOR_PUSH {
                            let arrived = Instant::now();
                            if let Some(payload_bytes) = extract_push_buffer(&msg) {
                                let parsed = tokio::task::spawn_blocking(move || {
                                    ax_tree::parse_payload(&payload_bytes)
                                })
                                .await;
                                match parsed {
                                    Ok(Ok(AxPayload::Dump(dump))) => {
                                        handle_parsed_dump(&state_bg, dump, arrived).await;
                                    }
                                    Ok(Ok(AxPayload::Answer(ans))) => {
                                        let mut st = state_bg.lock().await;
                                        if let Some(ans) = st.answer_open(ans) {
                                            if st.answers.len() >= 32 {
                                                st.answers.pop_front();
                                            }
                                            st.answers.push_back((arrived, ans));
                                        }
                                    }
                                    Ok(Ok(AxPayload::Notification(_))) => {}
                                    Ok(Err(err)) => {
                                        debug!("remoteAXService payload parse failed: {err}");
                                        let mut st = state_bg.lock().await;
                                        st.unparsed += 1;
                                    }
                                    Err(join_err) => {
                                        debug!("remoteAXService parse worker failed: {join_err}");
                                        let mut st = state_bg.lock().await;
                                        st.unparsed += 1;
                                    }
                                }
                                notify_bg.notify_waiters();
                            }
                        }
                    }
                    Err(err) => {
                        debug!("remoteAXService reader ended: {err}");
                        break;
                    }
                }
            }
            closed_bg.store(true, Ordering::SeqCst);
            notify_bg.notify_waiters();
        });

        let is = |name: &str, value: &str| std::env::var_os(name).is_some_and(|v| v == value);
        let quick = is("AGENT_IPHONE_QUICK_AX", "1");
        let conn = Self {
            writer,
            state,
            notify,
            closed,
            next_id: AtomicU32::new(1),
            opened: Instant::now(),
            quick,
            snapshots: quick && !is("AGENT_IPHONE_SNAPSHOTS", "0"),
            reader_task,
        };
        conn.subscribe().await?;
        {
            let mut st = conn.state.lock().await;
            st.asked_at = Some(conn.opened);
            st.answer_due = true;
        }
        Ok(conn)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Mark cached AX snapshots taken before now as stale after a mutating UI action
    /// so follow-up `phone_find` / `phone_read` calls never return pre-tap state.
    pub async fn invalidate_cache(&self) {
        let mut st = self.state.lock().await;
        st.mutated_at = Some(Instant::now());
        st.whole_at = None;
        st.read = None;
        st.dragged = false;
        st.hidden.clear();
    }

    /// The same after a drag. That stays in the app it's done in, so a quick read can follow it.
    pub async fn invalidate_cache_after_drag(&self) {
        let mut st = self.state.lock().await;
        st.mutated_at = Some(Instant::now());
        st.dragged = true;
        st.hidden.clear();
    }

    fn invocation(&self, selector: &str, aux_values: Vec<AuxValue>) -> Vec<u8> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let header = MessageHeader::new(0, 1, id, 0, 0, false);
        let msg = Message::new(
            header,
            PayloadHeader::method_invocation(),
            Some(Aux::from_values(aux_values)),
            Some(plist::Value::String(selector.to_string())),
        );
        msg.serialize()
    }

    async fn send_invoke(&self, selector: &str, aux_values: Vec<AuxValue>) -> ProtocolResult<()> {
        self.send(&self.invocation(selector, aux_values)).await
    }

    async fn send(&self, bytes: &[u8]) -> ProtocolResult<()> {
        let mut w = self.writer.lock().await;
        w.write_all(bytes).await?;
        w.flush().await?;
        Ok(())
    }

    async fn subscribe(&self) -> ProtocolResult<()> {
        self.send_invoke(
            SELECTOR_SUBSCRIBE,
            vec![AuxValue::archived_value(plist::Value::Boolean(true))],
        )
        .await
    }

    /// Best-effort unsubscribe (`clientNeedsAccessibility:(false)`) before dropping a stalled stream.
    pub async fn unsubscribe(&self) -> ProtocolResult<()> {
        self.send_invoke(
            SELECTOR_SUBSCRIBE,
            vec![AuxValue::archived_value(plist::Value::Boolean(false))],
        )
        .await
    }

    /// Ask the phone for a fresh accessibility dump.
    pub async fn request(&self) -> ProtocolResult<Instant> {
        self.subscribe().await?;
        let now = Instant::now();
        let mut st = self.state.lock().await;
        st.asked_at = Some(now);
        st.answer_due = true;
        Ok(now)
    }

    /// Ask one attribute of one element (`processDataFromHost:`).
    pub async fn ask(
        &self,
        key: ObjKey,
        attribute: i64,
        timeout: Duration,
    ) -> ProtocolResult<Option<crate::ax_archive::KaValue>> {
        let request = ax_tree::attribute_request(key, attribute)?;
        let answer = self.answer_to(request, key, attribute, timeout).await?;
        Ok(answer.map(|a| a.value))
    }

    /// Send any request about `key` and wait for its answer. Those to anything but a question about
    /// an attribute may not say which element they're about.
    pub(crate) async fn answer_to(
        &self,
        request: Vec<u8>,
        key: ObjKey,
        attribute: i64,
        timeout: Duration,
    ) -> ProtocolResult<Option<AxAnswer>> {
        let asked = Instant::now();
        self.send_invoke(SELECTOR_ASK, vec![AuxValue::primitive_buffer(request)])
            .await?;
        let deadline = asked + timeout;
        let answer = wait_on_state(&self.state, &self.notify, deadline, |st| {
            if let Some(pos) = st.answers.iter().position(|(at, ans)| {
                *at >= asked
                    && ans.attribute == attribute
                    && (ans.key == Some(key) || (attribute == 0 && ans.key.is_none()))
            }) {
                let (_, ans) = st.answers.remove(pos).unwrap();
                return std::ops::ControlFlow::Break(Some(ans));
            }
            if self.is_closed() {
                return std::ops::ControlFlow::Break(None);
            }
            std::ops::ControlFlow::Continue(deadline)
        })
        .await;
        Ok(answer.flatten())
    }

    /// Ask them all at once, and once more for those that aren't answered. What's still missing at
    /// `deadline` is the error.
    async fn ask_all(
        &self,
        questions: &[Question],
        deadline: Instant,
    ) -> ProtocolResult<Result<Answers, Vec<Question>>> {
        let asked = Instant::now();
        let mut missing = questions.to_vec();
        let quiet = match questions.iter().any(|q| q.1 == SNAPSHOT) {
            true => SNAPSHOT_RETRY,
            false => QUICK_RETRY,
        };
        for again in [false, true] {
            let mut bytes = Vec::new();
            for &(key, attribute) in &missing {
                let req = match attribute {
                    FRONT => ax_tree::front_request(key),
                    SNAPSHOT => {
                        let parameter = snapshot_read::parameter();
                        ax_tree::attribute_request_as(key, attribute, 0, Some(parameter))
                    }
                    _ => ax_tree::attribute_request(key, attribute),
                }?;
                bytes.extend(self.invocation(SELECTOR_ASK, vec![AuxValue::primitive_buffer(req)]));
            }
            let unparsed = {
                let mut st = self.state.lock().await;
                st.asking(&missing, again, Instant::now());
                st.unparsed
            };
            self.send(&bytes).await?;
            wait_on_state(&self.state, &self.notify, deadline, |st| {
                let retry = match st.heard_at {
                    Some(at) if !again => at + quiet,
                    _ => deadline,
                };
                if st.open.values().all(|o| o.answer.is_some())
                    || self.is_closed()
                    || st.unparsed > unparsed
                    || Instant::now() >= retry
                {
                    return std::ops::ControlFlow::Break(());
                }
                std::ops::ControlFlow::Continue(retry)
            })
            .await;
            missing = self.state.lock().await.missing();
            debug!(
                target: TIMING,
                "asked {} questions {} ms, {} unanswered{}",
                questions.len(),
                asked.elapsed().as_millis(),
                missing.len(),
                if again { " also the second time" } else { "" }
            );
            if missing.is_empty() || self.is_closed() || Instant::now() >= deadline {
                break;
            }
        }
        if !missing.is_empty() {
            return Ok(Err(missing));
        }
        let mut st = self.state.lock().await;
        if questions.iter().any(|q| q.1 == FRONT) {
            st.says_front = Some(true);
        }
        let open = std::mem::take(&mut st.open);
        let answers = open.into_iter().filter_map(|(q, o)| Some((q, o.answer?)));
        Ok(Ok(answers.collect()))
    }

    /// A picture was taken, which changes nothing on the screen.
    pub async fn pictured(&self, took: Duration) {
        self.state.lock().await.pictures += took;
    }

    /// Whether the phone says that the app of this reading is still in front and as it was.
    async fn still_there(&self, last: &Dump, deadline: Instant) -> ProtocolResult<bool> {
        let deadline = deadline.min(Instant::now() + STILL_THERE_WAIT);
        let asked = quick_read::still_there(last);
        match self.ask_all(&asked, deadline).await? {
            Ok(answers) => Ok(quick_read::is_still_there(last, answers)),
            Err(_) => {
                self.state.lock().await.open.clear();
                Ok(false)
            }
        }
    }

    /// Read the screen after a drag by asking about single elements, see [`crate::quick_read`], or
    /// say why that can't be relied on.
    async fn read_quick(&self, deadline: Instant) -> ProtocolResult<Result<(u64, Arc<Dump>), Why>> {
        let started = Instant::now();
        let deadline = deadline.min(started + QUICK_WAIT);
        let (last, leaves_out, ask_front) = {
            let st = self.state.lock().await;
            match st.quick_after(started) {
                Ok(last) => {
                    let leaves_out = st.leaves_out.as_ref() == Some(&last.applications);
                    let ask_front = st.asks_front(&last);
                    (last, leaves_out, ask_front)
                }
                Err(why) => return Ok(Err(why)),
            }
        };
        let mut reading = match QuickRead::after(&last, leaves_out, ask_front) {
            Ok(reading) => reading,
            Err(why) => return Ok(Err(why)),
        };
        if let Err(why) = self.all_rounds(&mut reading, deadline).await? {
            if why == HIDDEN {
                self.state.lock().await.hidden = reading.hidden();
            }
            return Ok(Err(why));
        }
        let mut st = self.state.lock().await;
        Ok(st.has_read(reading.into_dump(), None, started))
    }

    /// Read the screen with a snapshot, see [`crate::snapshot_read`], or say why that can't be
    /// relied on.
    async fn read_by_snapshot(
        &self,
        deadline: Instant,
    ) -> ProtocolResult<Result<(u64, Arc<Dump>), Why>> {
        if !self.snapshots {
            return Ok(Err("reads by snapshot are off"));
        }
        let started = Instant::now();
        let deadline = deadline.min(started + SNAPSHOT_WAIT);
        let (last, leaves_out, known) = {
            let st = self.state.lock().await;
            match st.snapshot_after(started) {
                Ok(last) => {
                    let leaves_out = st.leaves_out.as_ref() == Some(&last.applications);
                    let known = st.home == Some((last.applications[0], false));
                    (last, leaves_out, known)
                }
                Err(why) => return Ok(Err(why)),
            }
        };
        let mut reading = match SnapshotRead::after(&last, leaves_out, known) {
            Ok(reading) => reading,
            Err(why) => return Ok(Err(why)),
        };
        let app = last.applications[0];
        let done = self.all_rounds(&mut reading, deadline).await?;
        let mut st = self.state.lock().await;
        if let Err(why) = done {
            match why {
                HIDDEN => st.hidden = reading.hidden(),
                HOME_SCREEN => st.home = Some((app, true)),
                NO_SNAPSHOT | NOT_IN_IT => st.no_snapshot += 1,
                _ => {}
            }
            debug!(target: TIMING, "no look by snapshot after {} ms: {why}", started.elapsed().as_millis());
            return Ok(Err(why));
        }
        st.home = Some((app, false));
        st.no_snapshot = 0;
        let list = reading.list();
        Ok(st.has_read(reading.into_dump(), list, started))
    }

    /// Ask what a reading wants to know until it has everything, or say why it can't.
    async fn all_rounds(
        &self,
        reading: &mut impl Rounds,
        deadline: Instant,
    ) -> ProtocolResult<Result<(), Why>> {
        loop {
            let answers = match self.ask_all(reading.questions(), deadline).await? {
                Ok(answers) => answers,
                Err(missing) => {
                    let mut st = self.state.lock().await;
                    return Ok(Err(st.unanswered(&missing, Instant::now())));
                }
            };
            let done = reading.answered(answers);
            if done == Ok(false) {
                continue;
            }
            self.state.lock().await.silent = 0;
            return Ok(done.map(|_| ()));
        }
    }

    /// The bundle id of an app on the last reading, as it says itself. The phone's list of processes
    /// has it too, but takes a connection of its own and up to 600 ms.
    pub(crate) async fn bundle_id(&self, pid: i64) -> Option<String> {
        if !self.quick {
            return None;
        }
        let app = {
            let st = self.state.lock().await;
            let (last, _) = st.read.as_ref()?;
            *last.applications.iter().find(|app| app.pid == pid)?
        };
        let question = (app, BUNDLE_ID);
        let answers = self.ask_all(&[question], Instant::now() + NAME_WAIT).await;
        match answers.ok()?.ok()?.remove(&question)? {
            KaValue::String(id) if !id.trim().is_empty() => Some(id),
            _ => None,
        }
    }

    /// Read a screen dump, optionally reusing a cached reading younger than `max_age`
    /// and optionally waiting for the `additional` second pass (`full = true`).
    pub async fn read_dump(
        &self,
        max_age: Option<Duration>,
        full: bool,
        timeout: Duration,
    ) -> ProtocolResult<(u64, Dump)> {
        self.read_dump_as(max_age, full, false, false, timeout)
            .await
    }

    /// `quick` is for a reading that only needs what a quick one has: nothing beyond the edges of
    /// the screen and nothing raw. It changes nothing without `AGENT_IPHONE_QUICK_AX=1`.
    async fn read_dump_as(
        &self,
        max_age: Option<Duration>,
        full: bool,
        quick: bool,
        but_pictures: bool,
        timeout: Duration,
    ) -> ProtocolResult<(u64, Dump)> {
        let refused: Option<Why> = match (self.quick, full, quick) {
            (false, ..) => Some("quick looks are off"),
            (_, true, _) => Some("everything was asked for"),
            (.., false) => Some("more than the screen was asked for"),
            _ => None,
        };
        let quick = refused.is_none();
        let started = Instant::now();
        let deadline = started + timeout;

        // Check cached reading first (clone only the Arc while holding the mutex).
        let mut got: Option<(u64, Arc<Dump>)> = None;
        if let Some(limit) = max_age {
            let st = self.state.lock().await;
            if quick
                && let Some((dump, at)) = &st.read
                && st.initial_at.is_none_or(|whole| *at > whole)
                && cache_is_fresh(*at, st.mutated_at, Instant::now(), limit)
            {
                got = Some((st.seq, Arc::clone(dump)));
            } else if let (Some(dump), Some(at)) = (&st.initial, st.initial_at) {
                if cache_is_fresh(at, st.mutated_at, Instant::now(), limit) {
                    got = Some((st.seq, Arc::clone(dump)));
                }
            }
        }

        // An app that shows nothing yet can show something any moment.
        got = got.filter(|(_, dump)| shows_something(dump));

        if let (None, Some(limit), true) = (&got, max_age, quick && but_pictures) {
            let last = self.state.lock().await.before_pictures(started, limit);
            if let Some((seq, dump)) = last
                && self.still_there(&dump, deadline).await?
            {
                debug!(target: TIMING, "look from before the picture {} ms", started.elapsed().as_millis());
                got = Some((seq, dump));
            }
        }

        if got.is_none() {
            let mut how = "by snapshot";
            let reading = match refused {
                Some(why) => Err(why),
                None => match self.read_by_snapshot(deadline).await? {
                    Err(why)
                        if ![ANOTHER_APP, HIDDEN, KEYBOARD, TURNED, TOO_MUCH].contains(&why) =>
                    {
                        how = "quick";
                        self.read_quick(deadline).await?
                    }
                    reading => reading,
                },
            };
            match reading {
                Ok(reading) => {
                    debug!(target: TIMING, "look {how} {} ms", started.elapsed().as_millis());
                    got = Some(reading);
                }
                Err(why) => {
                    debug!(target: TIMING, "look whole after {} ms: {why}", started.elapsed().as_millis());
                }
            }
        }

        if got.is_none() {
            let (mut asked_at, mut seq_before_ask) = {
                let st = self.state.lock().await;
                if st.initial.is_none() && self.opened.elapsed() < ASK_AGAIN {
                    (self.opened, st.seq)
                } else {
                    let seq_now = st.seq;
                    drop(st);
                    (self.request().await?, seq_now)
                }
            };

            while Instant::now() < deadline {
                let step_deadline = (asked_at + ASK_AGAIN).min(deadline);
                got = wait_on_state(&self.state, &self.notify, step_deadline, |st| {
                    let now = Instant::now();
                    let mut wait_until = step_deadline;
                    if let (Some(dump), Some(at)) = (&st.initial, st.initial_at) {
                        match classify_fresh_dump(
                            st.seq,
                            seq_before_ask,
                            at,
                            asked_at,
                            POST_DUMP_QUIESCENCE,
                            now,
                        ) {
                            FreshDumpDecision::Accept => {
                                return std::ops::ControlFlow::Break(Some((
                                    st.seq,
                                    Arc::clone(dump),
                                )));
                            }
                            FreshDumpDecision::WaitSettle(settle_at) => {
                                wait_until = step_deadline.min(settle_at);
                            }
                            FreshDumpDecision::WaitNext => {}
                        }
                    }
                    if self.is_closed() {
                        return std::ops::ControlFlow::Break(None);
                    }
                    std::ops::ControlFlow::Continue(wait_until)
                })
                .await
                .flatten();
                if got.is_some() || self.is_closed() || Instant::now() >= deadline {
                    break;
                }
                seq_before_ask = self.state.lock().await.seq;
                asked_at = self.request().await?;
            }
            let ms = started.elapsed().as_millis();
            match &got {
                Some((_, dump)) => {
                    let many = dump.elements.len();
                    debug!(target: TIMING, "whole list {ms} ms, {many} elements");
                }
                None => debug!(target: TIMING, "no list after {ms} ms"),
            }
            if let Some((_, dump)) = &got {
                let mut st = self.state.lock().await;
                st.read = Some((Arc::clone(dump), asked_at));
                st.list = None;
                st.dragged = false;
                st.pictures = Duration::ZERO;
                let hidden = std::mem::take(&mut st.hidden);
                if !hidden.is_empty() {
                    let there = hidden.iter().filter(|k| dump.elements.contains_key(k));
                    let there = there.count();
                    debug!(target: TIMING, "of {} hidden ones {there} in the whole", hidden.len());
                    st.leaves_out = (there == 0).then(|| dump.applications.clone());
                }
            }
        }

        let (seq, dump_arc) = match got {
            Some(pair) => pair,
            None => {
                let st = self.state.lock().await;
                return Err(ProtocolError::AxTimeout(format!(
                    "No accessibility tree within {} ms ({} empty, {} unparsed)",
                    started.elapsed().as_millis(),
                    st.empty,
                    st.unparsed
                )));
            }
        };

        // Fast-path: if the merged `Additional` dump for this `seq` is already ready, return it
        // immediately with zero waiting.
        if full {
            let ready_full = {
                let st = self.state.lock().await;
                if st.full_seq == seq {
                    st.full.as_ref().map(Arc::clone)
                } else {
                    None
                }
            };
            if let Some(merged_arc) = ready_full {
                return Ok((seq, (*merged_arc).clone()));
            }
        }

        // Skip the `SECOND_PASS_WAIT` stall when callers don't need the additional pass or
        // when the initial dump already carries accessibility identifiers.
        if !full || dump_arc.has_identifiers() {
            return Ok((seq, (*dump_arc).clone()));
        }

        let full_deadline = (Instant::now() + SECOND_PASS_WAIT).min(deadline);
        let merged = wait_on_state(&self.state, &self.notify, full_deadline, |st| {
            if st.full_seq == seq {
                if let Some(merged) = &st.full {
                    return std::ops::ControlFlow::Break(Some(Arc::clone(merged)));
                }
            }
            if st.seq > seq || self.is_closed() {
                return std::ops::ControlFlow::Break(None);
            }
            std::ops::ControlFlow::Continue(full_deadline)
        })
        .await
        .flatten();
        let final_arc = merged.unwrap_or(dump_arc);
        Ok((seq, (*final_arc).clone()))
    }

    /// Scroll the list most of the texts are in by a page, with accessibility's own action and no
    /// touch, and read what that brought.
    ///
    /// It answers as soon as the texts have moved, also when they still glide: a snapshot has all
    /// positions from the same moment, and what's on both shows that nothing was skipped.
    pub async fn scroll_page(&self, up: bool, timeout: Duration) -> ProtocolResult<PageScroll> {
        let started = Instant::now();
        let deadline = started + timeout;
        let cannot = |why: Why| {
            ProtocolError::AxUnavailable(format!("This can't be scrolled by a page: {why}"))
        };
        let recent = {
            let st = self.state.lock().await;
            let read = st.read.as_ref().filter(|(_, at)| {
                !st.dragged && cache_is_fresh(*at, st.mutated_at, started, PAGE_AGE)
            });
            read.map(|(dump, _)| Arc::clone(dump)).zip(st.list.clone())
        };
        let (before, list) = match recent {
            Some(recent) => recent,
            None => {
                let (_, dump) = self.read_by_snapshot(deadline).await?.map_err(cannot)?;
                let list = self.state.lock().await.list.clone();
                (
                    dump,
                    list.ok_or_else(|| cannot("there's no list with texts"))?,
                )
            }
        };
        let mut tries = 0;
        loop {
            let asked = Instant::now();
            tries += 1;
            let request = ax_tree::page_request(list.key, up)?;
            self.send_invoke(SELECTOR_ASK, vec![AuxValue::primitive_buffer(request)])
                .await?;
            self.invalidate_cache_after_drag().await;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let (seq, now) = self.read_dump_as(None, false, true, false, left).await?;
                let far = snapshot_read::moved(&before, &list, &now);
                let moved = far.map(|far| if up { far } else { -far });
                debug!(target: TIMING, "part page after {} ms, moved {moved:?}", started.elapsed().as_millis());
                // Nothing moves at the end of the list. A page can also get lost, so if the phone
                // doesn't say no, one more has to move nothing.
                let still = moved == Some(0.0);
                let said = match still {
                    true => {
                        self.wait_for_answer(list.key, asked, Duration::ZERO, true)
                            .await?
                    }
                    false => None,
                };
                let no = said == Some(KaValue::Bool(false));
                let waited = asked.elapsed() >= PAGE_WAIT;
                if !still || no || (waited && tries == 2) {
                    let screen = ax_tree::build_screen(&now, false, false);
                    return Ok(PageScroll {
                        seq,
                        screen,
                        moved,
                        at_end: still,
                    });
                }
                if waited {
                    break;
                }
            }
        }
    }

    /// Perform a native AX action (`requestType = 7`) on `key` via `processDataFromHost:`.
    pub async fn perform_action(
        &self,
        key: ObjKey,
        action: AxAction,
        parameters: Option<plist::Value>,
        timeout: Duration,
    ) -> ProtocolResult<Option<crate::ax_archive::KaValue>> {
        let req_bytes = ax_tree::action_request(key, action, parameters)?;
        let asked = Instant::now();
        self.send_invoke(SELECTOR_ASK, vec![AuxValue::primitive_buffer(req_bytes)])
            .await?;
        self.invalidate_cache().await;
        self.wait_for_answer(key, asked, timeout, true).await
    }

    /// Mutate an accessibility attribute (`requestType = 8`, `SetAttribute`) on `key` via `processDataFromHost:`.
    pub async fn set_attribute(
        &self,
        key: ObjKey,
        attribute: i64,
        value: plist::Value,
        timeout: Duration,
    ) -> ProtocolResult<Option<crate::ax_archive::KaValue>> {
        let req_bytes = ax_tree::set_attribute_request(key, attribute, value)?;
        let asked = Instant::now();
        self.send_invoke(SELECTOR_ASK, vec![AuxValue::primitive_buffer(req_bytes)])
            .await?;
        self.invalidate_cache().await;
        self.wait_for_answer(key, asked, timeout, true).await
    }

    async fn wait_for_answer(
        &self,
        key: ObjKey,
        asked: Instant,
        timeout: Duration,
        allow_unkeyed: bool,
    ) -> ProtocolResult<Option<crate::ax_archive::KaValue>> {
        let deadline = asked + timeout;
        let val = wait_on_state(&self.state, &self.notify, deadline, |st| {
            // iOS 27 `AXPTranslator` omits `associatedTranslationObject` (`key == None`,
            // `attribute == 0`) on `Action` / `SetAttribute` replies while returning `Bool(true|false)`.
            if let Some(pos) = st.answers.iter().position(|(at, ans)| {
                *at >= asked
                    && (ans.key == Some(key)
                        || (allow_unkeyed && ans.key.is_none() && ans.attribute == 0))
            }) {
                let (_, ans) = st.answers.remove(pos).unwrap();
                return std::ops::ControlFlow::Break(Some(ans.value));
            }
            if self.is_closed() {
                return std::ops::ControlFlow::Break(None);
            }
            std::ops::ControlFlow::Continue(deadline)
        })
        .await;
        Ok(val.flatten())
    }

    /// Read a screen dump with explicit [`AxReadOptions`], including fast `initial_dump_only` mode.
    pub async fn read_dump_with_options(
        &self,
        options: AxReadOptions,
    ) -> ProtocolResult<(u64, Dump)> {
        let want_full = options.full && !options.initial_dump_only;
        let quick = !options.include_offscreen && !options.raw;
        let (max_age, timeout) = (options.max_age, options.timeout);
        self.read_dump_as(max_age, want_full, quick, options.but_pictures, timeout)
            .await
    }

    /// Read and build a structured `AxScreen` with explicit [`AxReadOptions`].
    pub async fn read_screen_with_options(
        &self,
        options: AxReadOptions,
    ) -> ProtocolResult<(u64, AxScreen)> {
        let (seq, dump) = self.read_dump_with_options(options).await?;
        let screen = ax_tree::build_screen(&dump, options.include_offscreen, options.raw);
        Ok((seq, screen))
    }

    /// Fast one-shot `InitialDump` reader that consumes the connection and closes immediately
    /// after receiving the first `InitialDump` (skipping the `Additional` second pass).
    pub async fn read_initial_dump_fast(
        self,
        timeout: Duration,
        include_offscreen: bool,
        raw: bool,
    ) -> ProtocolResult<(u64, AxScreen)> {
        let res = self
            .read_screen_with_options(AxReadOptions {
                max_age: None,
                full: false,
                initial_dump_only: true,
                include_offscreen,
                raw,
                but_pictures: false,
                timeout,
            })
            .await;
        self.close();
        res
    }

    /// Read and build a structured `AxScreen`.
    pub async fn read_screen(
        &self,
        max_age: Option<Duration>,
        full: bool,
        include_offscreen: bool,
        raw: bool,
    ) -> ProtocolResult<(u64, AxScreen)> {
        let quick = !include_offscreen && !raw;
        let (seq, dump) = self
            .read_dump_as(max_age, full, quick, false, READ_TIMEOUT)
            .await?;
        let screen = ax_tree::build_screen(&dump, include_offscreen, raw);
        Ok((seq, screen))
    }

    pub fn close(self) {
        self.closed.store(true, Ordering::SeqCst);
        self.reader_task.abort();
    }
}

impl Drop for RemoteAxConnection {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.reader_task.abort();
    }
}

fn extract_push_buffer(msg: &Message) -> Option<Vec<u8>> {
    let aux = msg.aux.as_ref()?;
    for val in &aux.values {
        if let Some(buf) = find_buffer_in_aux(val) {
            return Some(buf);
        }
    }
    None
}

fn find_buffer_in_aux(val: &AuxValue) -> Option<Vec<u8>> {
    match val {
        AuxValue::Array(bytes) if !bytes.is_empty() => Some(bytes.clone()),
        AuxValue::PrimitiveDictionary(entries) => {
            for (_, vals) in entries {
                for v in vals {
                    if let Some(found) = find_buffer_in_aux(v) {
                        return Some(found);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

async fn handle_parsed_dump(state: &Mutex<AxState>, dump: Dump, arrived: Instant) {
    if dump.elements.is_empty() || dump.applications.is_empty() {
        let mut st = state.lock().await;
        st.empty += 1;
        return;
    }
    match dump.kind {
        DumpKind::Initial => {
            let mut st = state.lock().await;
            accept_initial_dump(&mut st, dump, arrived);
        }
        DumpKind::Additional | DumpKind::Other => {
            // Snapshot the Arc<Dump> briefly under the lock, then perform the CPU-bound
            // `same_elements` check + `absorb` merge completely outside the mutex.
            let snapshot = {
                let st = state.lock().await;
                st.initial.as_ref().map(|init| (st.seq, Arc::clone(init)))
            };
            let Some((base_seq, initial_arc)) = snapshot else {
                warn!("received additional AX dump before initial dump");
                return;
            };
            let merged_opt = tokio::task::spawn_blocking(move || {
                if initial_arc.same_elements(&dump) {
                    let mut merged = (*initial_arc).clone();
                    merged.absorb(&dump);
                    Some(Arc::new(merged))
                } else {
                    None
                }
            })
            .await
            .ok()
            .flatten();
            if let Some(merged_arc) = merged_opt {
                let mut st = state.lock().await;
                if st.seq == base_seq {
                    st.full = Some(merged_arc);
                    st.full_seq = base_seq;
                }
            }
        }
    }
}

fn accept_initial_dump(state: &mut AxState, dump: Dump, arrived: Instant) {
    state.seq += 1;
    let answers = state.answer_due
        && state
            .asked_at
            .map(|asked| arrived >= asked)
            .unwrap_or(false);
    if answers {
        state.answer_due = false;
    }
    state.initial = Some(Arc::new(dump));
    state.initial_at = Some(arrived);
    state.whole_at = Some(arrived);
}

/// Whether there's anything on it besides the app itself.
fn shows_something(dump: &Dump) -> bool {
    let screen = ax_tree::build_screen(dump, false, false);
    let itself = |k: &ObjKey| dump.applications.contains(k);
    let mut elements = screen.elements.iter();
    elements.any(|e| !e.key.as_ref().is_some_and(itself))
}

fn cache_is_fresh(
    captured_at: Instant,
    mutated_at: Option<Instant>,
    now: Instant,
    max_age: Duration,
) -> bool {
    now.saturating_duration_since(captured_at) <= max_age
        && mutated_at.is_none_or(|m| captured_at > m)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FreshDumpDecision {
    /// Dump is fresh and post-dump quiescence has elapsed; return immediately.
    Accept,
    /// A new dump arrived after `asked_at`; wait until `settle_at` (`arrived + quiescence`) so
    /// any burst follow-up frame can supersede it without imposing a 700ms fixed floor.
    WaitSettle(Instant),
    /// No fresh post-ask dump yet; keep waiting until `step_deadline`.
    WaitNext,
}

/// Waits until `check` returns `ControlFlow::Break(value)` or `deadline` expires.
///
/// Registers and enables the `Notify::notified()` future *before* locking `state`
/// on every iteration so a concurrent `notify_waiters()` called immediately after
/// unlocking `state` (before polling `notified`) is never lost.
async fn wait_on_state<S, T, F>(
    state: &Mutex<S>,
    notify: &Notify,
    deadline: Instant,
    mut check: F,
) -> Option<T>
where
    F: FnMut(&mut S) -> std::ops::ControlFlow<T, Instant>,
{
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let wait_until = {
            let mut guard = state.lock().await;
            match check(&mut guard) {
                std::ops::ControlFlow::Break(val) => return Some(val),
                std::ops::ControlFlow::Continue(until) => until.min(deadline),
            }
        };

        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        if now >= wait_until {
            continue;
        }
        let _ = tokio::time::timeout(wait_until - now, notified).await;
    }
}

fn classify_fresh_dump(
    seq: u64,
    seq_before_ask: u64,
    arrived: Instant,
    asked_at: Instant,
    quiescence: Duration,
    now: Instant,
) -> FreshDumpDecision {
    if seq > seq_before_ask && arrived >= asked_at {
        let settle_at = arrived + quiescence;
        if now >= settle_at {
            FreshDumpDecision::Accept
        } else {
            FreshDumpDecision::WaitSettle(settle_at)
        }
    } else {
        FreshDumpDecision::WaitNext
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ax_archive::KaValue;
    use crate::ax_tree::{ATTR_HINT, ATTR_IDENTIFIER, ATTR_LABEL};

    #[test]
    fn fast_warm_ax_reply_settles_after_short_quiescence_without_700ms_floor() {
        let asked_at = Instant::now();
        // Fast reply arrives 20ms after ask.
        let fast_arrived = asked_at + Duration::from_millis(20);
        let expected_settle = fast_arrived + POST_DUMP_QUIESCENCE;

        // Immediately on arrival: wait only for post-dump quiescence (~100ms), NOT 700ms.
        assert_eq!(
            classify_fresh_dump(
                11,
                10,
                fast_arrived,
                asked_at,
                POST_DUMP_QUIESCENCE,
                fast_arrived
            ),
            FreshDumpDecision::WaitSettle(expected_settle)
        );
        assert!(
            expected_settle.duration_since(asked_at) < Duration::from_millis(250),
            "quiescence settle must be far faster than the legacy 700ms floor"
        );

        // Once post-dump quiescence elapses (~120ms total) with no superseding dump: accept!
        assert_eq!(
            classify_fresh_dump(
                11,
                10,
                fast_arrived,
                asked_at,
                POST_DUMP_QUIESCENCE,
                expected_settle
            ),
            FreshDumpDecision::Accept
        );

        // Pre-ask stale dump (seq unchanged) must never be accepted early.
        assert_eq!(
            classify_fresh_dump(
                10,
                10,
                asked_at,
                asked_at,
                POST_DUMP_QUIESCENCE,
                asked_at + Duration::from_secs(1)
            ),
            FreshDumpDecision::WaitNext
        );

        // Superseding dump shifts the quiescence window forward to the latest frame.
        let second_arrived = asked_at + Duration::from_millis(70);
        assert_eq!(
            classify_fresh_dump(
                12,
                10,
                second_arrived,
                asked_at,
                POST_DUMP_QUIESCENCE,
                second_arrived + Duration::from_millis(30)
            ),
            FreshDumpDecision::WaitSettle(second_arrived + POST_DUMP_QUIESCENCE)
        );
    }

    #[tokio::test]
    async fn additional_dump_merges_outside_mutex_and_rejects_stale_seq() {
        let state = Mutex::new(AxState::default());
        let key = ObjKey {
            pid: 42,
            object_id: 1,
        };

        let mut initial = Dump::new(DumpKind::Initial, "initial".into());
        initial.applications.push(key);
        {
            let el = initial.touch(key);
            el.is_application = true;
            el.attrs
                .insert(ATTR_LABEL, KaValue::String("Continue".into()));
        }
        let t0 = Instant::now();
        handle_parsed_dump(&state, initial, t0).await;

        let mut additional = Dump::new(DumpKind::Additional, "additional".into());
        additional.applications.push(key);
        {
            let el = additional.touch(key);
            el.is_application = true;
            el.attrs
                .insert(ATTR_IDENTIFIER, KaValue::String("btn_continue".into()));
            el.attrs
                .insert(ATTR_HINT, KaValue::String("Proceeds to checkout".into()));
        }
        handle_parsed_dump(&state, additional, t0 + Duration::from_millis(30)).await;

        let st = state.lock().await;
        assert_eq!(st.seq, 1);
        assert_eq!(st.full_seq, 1);
        let merged = st.full.as_ref().expect("merged full dump should exist");
        assert!(merged.has_identifiers());
        assert_eq!(
            merged.elements[&key]
                .attrs
                .get(&ATTR_IDENTIFIER)
                .and_then(KaValue::as_str),
            Some("btn_continue")
        );
        assert_eq!(
            merged.elements[&key]
                .attrs
                .get(&ATTR_HINT)
                .and_then(KaValue::as_str),
            Some("Proceeds to checkout")
        );
        assert_eq!(
            merged.elements[&key]
                .attrs
                .get(&ATTR_LABEL)
                .and_then(KaValue::as_str),
            Some("Continue")
        );
    }

    #[test]
    fn cache_freshness_rejects_snapshots_captured_before_mutation() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(200);
        let t2 = t0 + Duration::from_millis(400);
        let limit = Duration::from_millis(1500);

        // Without mutation, a 200ms-old snapshot is fresh.
        assert!(cache_is_fresh(t0, None, t1, limit));
        // After a mutating action at t1, the pre-mutation snapshot at t0 is stale even within max_age.
        assert!(!cache_is_fresh(t0, Some(t1), t2, limit));
        // A post-mutation snapshot at t2 (> t1) is fresh again.
        assert!(cache_is_fresh(
            t2,
            Some(t1),
            t2 + Duration::from_millis(100),
            limit
        ));
    }

    #[tokio::test]
    async fn wait_on_state_does_not_lose_concurrent_notify_waiters() {
        let state = Arc::new(Mutex::new(false));
        let notify = Arc::new(Notify::new());
        let unlocked = Arc::new(Notify::new());

        let state_bg = Arc::clone(&state);
        let notify_bg = Arc::clone(&notify);
        let unlocked_bg = Arc::clone(&unlocked);

        // Producer updates state and calls `notify_waiters()` immediately once
        // the waiter drops the lock after its first check.
        let producer = tokio::spawn(async move {
            unlocked_bg.notified().await;
            {
                let mut guard = state_bg.lock().await;
                *guard = true;
            }
            notify_bg.notify_waiters();
        });

        let started = Instant::now();
        let mut first_check = true;
        let result = wait_on_state(&state, &notify, started + Duration::from_secs(5), |ready| {
            if *ready {
                std::ops::ControlFlow::Break(true)
            } else {
                if first_check {
                    first_check = false;
                    unlocked.notify_one();
                }
                std::ops::ControlFlow::Continue(started + Duration::from_secs(5))
            }
        })
        .await;

        producer.await.unwrap();
        assert_eq!(result, Some(true));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "wakeup should not stall on lost notify_waiters() (took {:?})",
            started.elapsed()
        );
    }

    #[test]
    fn answer_matcher_accepts_unkeyed_ios27_action_reply_only_when_allowed() {
        let target = ObjKey {
            pid: 37093,
            object_id: 12345,
        };
        let other = ObjKey {
            pid: 37093,
            object_id: 99999,
        };
        let asked = Instant::now();
        let unkeyed_action = AxAnswer {
            key: None,
            attribute: 0,
            value: KaValue::Bool(true),
            error: 0,
            request: 7,
        };
        let keyed_attr = AxAnswer {
            key: Some(other),
            attribute: ATTR_LABEL,
            value: KaValue::String("other".into()),
            error: 0,
            request: 2,
        };

        let mut answers = VecDeque::from([
            (asked + Duration::from_millis(5), keyed_attr),
            (asked + Duration::from_millis(10), unkeyed_action),
        ]);

        // Unkeyed action answer matches when `allow_unkeyed = true`.
        let matched = answers.iter().position(|(at, ans)| {
            *at >= asked && (ans.key == Some(target) || (ans.key.is_none() && ans.attribute == 0))
        });
        assert_eq!(matched, Some(1));
        let (_, ans) = answers.remove(matched.unwrap()).unwrap();
        assert_eq!(ans.value, KaValue::Bool(true));

        // Keyed answer for another element must NOT match.
        let non_match = answers.iter().position(|(at, ans)| {
            *at >= asked && (ans.key == Some(target) || (ans.key.is_none() && ans.attribute == 0))
        });
        assert_eq!(non_match, None);
    }

    use crate::quick_read::made_up;
    use std::sync::Mutex as StdMutex;

    /// A made-up phone: what's on it, whether it answers questions, and how often it was asked for a
    /// whole dump, which takes it 300 ms.
    #[derive(Debug)]
    pub(crate) struct Phone {
        pub(crate) shows: StdMutex<Dump>,
        mute: AtomicBool,
        dumps: AtomicU32,
        /// Its answers from while it was mute. They come when the same is asked again.
        held: StdMutex<Vec<(Question, Vec<u8>)>>,
        /// It closes every new connection at once.
        pub(crate) closes: AtomicBool,
        /// Close the one that's open.
        pub(crate) hang_up: Notify,
        /// What it says to a request, if it's none of the usual answers.
        pub(crate) says: StdMutex<Option<Says>>,
        /// The next question about each of these attributes gets no answer.
        drops: StdMutex<Vec<i64>>,
        /// What it shows after each page that's scrolled. One that's missing gets lost, and after
        /// the last it says no.
        pub(crate) pages: StdMutex<VecDeque<Option<Dump>>>,
        /// Which actions it was asked for, with their numbers.
        pub(crate) acted: StdMutex<Vec<(ObjKey, i64)>>,
        /// How many snapshots it was asked for.
        snapshots: AtomicU32,
    }

    pub(crate) type Says = fn(&KaValue, ObjKey, i64) -> Option<KaValue>;

    impl Phone {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                shows: StdMutex::new(made_up::chat(&BEFORE)),
                mute: AtomicBool::new(false),
                dumps: AtomicU32::new(0),
                held: StdMutex::default(),
                closes: AtomicBool::new(false),
                hang_up: Notify::new(),
                says: StdMutex::default(),
                drops: StdMutex::default(),
                pages: StdMutex::default(),
                acted: StdMutex::default(),
                snapshots: AtomicU32::new(0),
            })
        }

        /// Its accessibility service on a port of this computer, and the handshake that leads there.
        pub(crate) async fn serve(self: &Arc<Self>) -> RsdHandshake {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let phone = Arc::clone(self);
            tokio::spawn(async move {
                while let Ok((io, _)) = listener.accept().await {
                    let phone = Arc::clone(&phone);
                    if !phone.closes.load(Ordering::SeqCst) {
                        tokio::spawn(async move {
                            tokio::select! {
                                () = Arc::clone(&phone).run(io) => {}
                                () = phone.hang_up.notified() => {}
                            }
                        });
                    }
                }
            });
            handshake(port)
        }

        pub(crate) fn show(&self, texts: &[(u64, &str, f64)]) {
            *self.shows.lock().unwrap() = made_up::chat(texts);
        }

        fn dumps(&self) -> u32 {
            self.dumps.load(Ordering::SeqCst)
        }

        async fn run(self: Arc<Self>, io: impl idevice::ReadWrite + 'static) {
            let (mut read, write) = tokio::io::split(io);
            let write = Arc::new(Mutex::new(write));
            let send = |bytes: Vec<u8>, after: u64| {
                let msg = Message::new(
                    MessageHeader::new(0, 1, 1, 0, 0, false),
                    PayloadHeader::method_invocation(),
                    Some(Aux::from_values(vec![AuxValue::primitive_buffer(bytes)])),
                    Some(plist::Value::String(SELECTOR_PUSH.into())),
                );
                let write = Arc::clone(&write);
                async move {
                    tokio::time::sleep(Duration::from_millis(after)).await;
                    let _ = write.lock().await.write_all(&msg.serialize()).await;
                }
            };
            while let Ok(msg) = Message::from_reader(&mut read).await {
                let selector = msg.data.as_ref().and_then(plist::Value::as_string);
                if selector != Some(SELECTOR_ASK) {
                    self.dumps.fetch_add(1, Ordering::SeqCst);
                    let dump = made_up::sent_dump(&self.shows.lock().unwrap());
                    tokio::spawn(send(dump, 300));
                    continue;
                }
                let bytes = extract_push_buffer(&msg).unwrap();
                let outer = crate::ax_archive::decode(&bytes).unwrap();
                let asked = crate::ax_archive::decode(outer.as_data().unwrap()).unwrap();
                let key = ObjKey::from_ka(asked.get("translation").unwrap()).unwrap();
                let attribute = asked.get("attributeType").unwrap().as_i64().unwrap();
                let dropped = {
                    let mut drops = self.drops.lock().unwrap();
                    let at = drops.iter().position(|a| *a == attribute);
                    at.map(|at| drops.remove(at))
                };
                if dropped.is_some() {
                    continue;
                }
                let kind = asked.get("requestType").unwrap().as_i64().unwrap();
                if attribute == SNAPSHOT {
                    self.snapshots.fetch_add(1, Ordering::SeqCst);
                }
                let says = *self.says.lock().unwrap();
                let value = says.and_then(|says| says(&asked, key, attribute));
                let value = value.or_else(|| {
                    let action = asked.get("actionType")?.as_i64().filter(|a| *a != 0)?;
                    self.acted.lock().unwrap().push((key, action));
                    let page = self.pages.lock().unwrap().pop_front();
                    if let Some(Some(page)) = &page {
                        *self.shows.lock().unwrap() = page.clone();
                    }
                    Some(KaValue::Bool(page.is_some()))
                });
                let value = value.unwrap_or_else(|| {
                    made_up::answer(&self.shows.lock().unwrap(), (key, attribute))
                });
                let answer = made_up::sent_value(value, (key, attribute), kind);
                // It always knows its app, so that only what's in there is late.
                if self.mute.load(Ordering::SeqCst) && key != made_up::APP {
                    self.held.lock().unwrap().push(((key, attribute), answer));
                    continue;
                }
                let late: Vec<_> = {
                    let mut held = self.held.lock().unwrap();
                    held.extract_if(.., |(q, _)| *q == (key, attribute))
                        .collect()
                };
                for bytes in late.into_iter().map(|(_, bytes)| bytes).chain([answer]) {
                    send(bytes, 0).await;
                }
            }
        }
    }

    #[derive(Debug)]
    struct Plug(Option<tokio::io::DuplexStream>);

    impl RsdProvider for Plug {
        async fn connect_to_service_port(
            &mut self,
            _: u16,
        ) -> Result<Box<dyn idevice::ReadWrite>, idevice::IdeviceError> {
            Ok(Box::new(self.0.take().unwrap()))
        }
    }

    pub(crate) const BEFORE: [(u64, &str, f64); 2] = [(10, "First", 200.0), (11, "Second", 300.0)];
    pub(crate) const AFTER: [(u64, &str, f64); 2] = [(10, "First", 500.0), (11, "Second", 600.0)];

    fn handshake(port: u16) -> RsdHandshake {
        let service = idevice::rsd::RsdService {
            entitlement: String::new(),
            port,
            uses_remote_xpc: false,
            features: None,
            service_version: None,
        };
        RsdHandshake {
            services: HashMap::from([(REMOTE_AX_SERVICE.to_string(), service)]),
            protocol_version: 1,
            properties: HashMap::new(),
            uuid: String::new(),
        }
    }

    async fn connected(quick: bool) -> (RemoteAxConnection, Arc<Phone>) {
        let phone = Phone::new();
        let (here, there) = tokio::io::duplex(1 << 20);
        tokio::spawn(Arc::clone(&phone).run(there));
        let handshake = handshake(1);
        let mut plug = Plug(Some(here));
        let opened = RemoteAxConnection::open(&handshake, &mut plug, Duration::from_secs(1)).await;
        let mut conn = opened.unwrap();
        conn.quick = quick;
        conn.snapshots = false;
        (conn, phone)
    }

    /// The same, and it reads by snapshot.
    async fn by_snapshot() -> (RemoteAxConnection, Arc<Phone>) {
        let (mut conn, phone) = connected(true).await;
        conn.snapshots = true;
        assert_eq!(first_text(&conn).await, 200.0);
        assert_eq!(phone.dumps(), 1, "nothing to go by yet");
        (conn, phone)
    }

    #[tokio::test]
    async fn a_snapshot_follows_any_action_but_nothing_that_comes_in_front() {
        let (conn, phone) = by_snapshot().await;
        // After a tap, after a drag, and twice in a row.
        phone.show(&AFTER);
        conn.invalidate_cache().await;
        assert_eq!(first_text(&conn).await, 500.0);
        phone.show(&BEFORE);
        conn.invalidate_cache_after_drag().await;
        assert_eq!(first_text(&conn).await, 200.0);
        assert_eq!(first_text(&conn).await, 200.0);
        assert_eq!(phone.dumps(), 1);
        // What's beyond the edges, or raw, still takes a whole one.
        for (beyond, raw) in [(true, false), (false, true)] {
            let dumps = phone.dumps();
            conn.read_screen(None, false, beyond, raw).await.unwrap();
            assert_eq!(phone.dumps(), dumps + 1);
        }

        // An alert comes in front, and the app behind it answers as before.
        *phone.says.lock().unwrap() = Some(|asked, key, attribute| {
            let behind = || made_up::answer(&made_up::chat(&BEFORE), (key, attribute));
            let front = asked.get("requestType")?.as_i64()? == ax_tree::REQUEST_APPLICATION;
            Some(match front {
                true => made_up::element(ALERT),
                false => behind(),
            })
        });
        let mut alert = made_up::nothing();
        alert.applications.push(ALERT);
        alert.touch(ALERT).is_application = true;
        let app = made_up::bare().elements[&made_up::APP].clone();
        *alert.touch(ALERT) = app;
        made_up::add(&mut alert, ALERT, APPROVE, Some("Approve"), 500.0);
        *phone.shows.lock().unwrap() = alert;
        let dumps = phone.dumps();
        let (_, screen) = conn.read_screen(None, false, false, false).await.unwrap();
        assert_eq!(phone.dumps(), dumps + 1);
        let mut said = screen.elements.iter().map(|e| e.label.as_deref());
        assert!(said.any(|l| l == Some("Approve")));
    }

    const ALERT: ObjKey = ObjKey {
        pid: 7,
        object_id: 1,
    };
    const APPROVE: ObjKey = ObjKey {
        pid: 7,
        object_id: 2,
    };

    #[tokio::test]
    async fn the_home_screen_is_asked_once_what_it_is_and_always_read_whole() {
        let (conn, phone) = by_snapshot().await;
        *phone.says.lock().unwrap() = Some(|_, _, attribute| {
            (attribute == BUNDLE_ID).then(|| KaValue::String("com.apple.springboard".into()))
        });
        for dumps in 2..5 {
            first_text(&conn).await;
            assert_eq!(phone.dumps(), dumps);
        }
        assert_eq!(phone.snapshots.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_app_says_its_own_name() {
        let (mut conn, phone) = by_snapshot().await;
        let pid = made_up::APP.pid;
        let name = conn.bundle_id(pid).await;
        assert_eq!(name.as_deref(), Some("com.apple.MobileSMS"));
        // Not for one that isn't on the screen, or one that doesn't know.
        assert_eq!(conn.bundle_id(pid + 1).await, None);
        *phone.says.lock().unwrap() =
            Some(|_, _, attribute| (attribute == BUNDLE_ID).then_some(KaValue::Null));
        assert_eq!(conn.bundle_id(pid).await, None);
        conn.quick = false;
        *phone.says.lock().unwrap() = None;
        assert_eq!(conn.bundle_id(pid).await, None);
    }

    #[tokio::test]
    async fn a_phone_without_snapshots_is_asked_twice() {
        let (conn, phone) = by_snapshot().await;
        *phone.says.lock().unwrap() =
            Some(|_, _, attribute| (attribute == SNAPSHOT).then_some(KaValue::Null));
        for dumps in 2..6 {
            assert_eq!(first_text(&conn).await, 200.0);
            assert_eq!(phone.dumps(), dumps);
        }
        assert_eq!(phone.snapshots.load(Ordering::SeqCst), SNAPSHOT_TRIES);
    }

    #[tokio::test]
    async fn a_whole_dump_that_is_too_old_is_not_gone_by() {
        let (conn, phone) = by_snapshot().await;
        let old = Instant::now().checked_sub(SNAPSHOT_TRUST);
        let Some(old) = old else { return };
        conn.state.lock().await.initial_at = Some(old);
        assert_eq!(first_text(&conn).await, 200.0);
        assert_eq!(phone.dumps(), 2);
        assert_eq!(phone.snapshots.load(Ordering::SeqCst), 0);
    }

    const TIME: Duration = Duration::from_secs(8);

    #[tokio::test]
    async fn a_page_says_how_far_it_went_and_what_it_brought() {
        let (conn, phone) = by_snapshot().await;
        let page = |y: f64| made_up::chat(&[(12, "Zeroth", y - 100.0), (10, "First", y)]);
        *phone.pages.lock().unwrap() = [Some(page(800.0)), Some(page(300.0))].into();
        let up = conn.scroll_page(true, TIME).await.unwrap();
        assert_eq!((up.moved, up.at_end), (Some(600.0), false));
        let said = up.screen.elements.iter().map(|e| e.label.as_deref());
        assert!(said.eq([
            Some("Messages"),
            Some("Someone"),
            Some("Zeroth"),
            Some("First")
        ]));
        // One look before the first page, and one after each.
        let down = conn.scroll_page(false, TIME).await.unwrap();
        assert_eq!((down.moved, down.at_end), (Some(500.0), false));
        assert_eq!(phone.snapshots.load(Ordering::SeqCst), 3);
        assert_eq!(phone.dumps(), 1);
        let list = made_up::LIST;
        let acted = phone.acted.lock().unwrap().clone();
        assert_eq!(acted, [(list, 12), (list, 6)]);

        // A finger dragged it since, so it looks again before the page.
        *phone.shows.lock().unwrap() = page(500.0);
        *phone.pages.lock().unwrap() = [Some(page(600.0))].into();
        conn.invalidate_cache_after_drag().await;
        let up = conn.scroll_page(true, TIME).await.unwrap();
        assert_eq!(up.moved, Some(100.0));
    }

    #[tokio::test]
    async fn the_end_of_a_list_is_where_the_phone_says_no_or_two_pages_move_nothing() {
        // It says no.
        let (conn, phone) = by_snapshot().await;
        let end = conn.scroll_page(true, TIME).await.unwrap();
        assert_eq!((end.moved, end.at_end), (Some(0.0), true));
        assert_eq!(phone.acted.lock().unwrap().len(), 1);

        // It says yes twice, and nothing moves.
        let (conn, phone) = by_snapshot().await;
        *phone.pages.lock().unwrap() = [None, None].into();
        let end = conn.scroll_page(true, TIME).await.unwrap();
        assert!(end.at_end);
        assert_eq!(phone.acted.lock().unwrap().len(), 2);

        // Only the first one got lost.
        let (conn, phone) = by_snapshot().await;
        *phone.pages.lock().unwrap() = [None, Some(made_up::chat(&AFTER))].into();
        let moved = conn.scroll_page(true, TIME).await.unwrap();
        assert_eq!((moved.moved, moved.at_end), (Some(300.0), false));

        // Nothing of what was there is left, so nobody can say what was skipped.
        let (conn, phone) = by_snapshot().await;
        let far = made_up::chat(&[(20, "Long ago", 200.0)]);
        *phone.pages.lock().unwrap() = [Some(far)].into();
        let far = conn.scroll_page(true, TIME).await.unwrap();
        assert_eq!((far.moved, far.at_end), (None, false));
    }

    #[tokio::test]
    async fn nothing_is_scrolled_that_was_not_read_by_snapshot() {
        let (conn, phone) = by_snapshot().await;
        *phone.shows.lock().unwrap() = made_up::bare();
        assert!(conn.scroll_page(true, TIME).await.is_err());
        phone.show(&BEFORE);
        *phone.says.lock().unwrap() =
            Some(|_, _, attribute| (attribute == FRONT).then_some(KaValue::Null));
        assert!(conn.scroll_page(true, TIME).await.is_err());
        assert!(phone.acted.lock().unwrap().is_empty());
    }

    /// Where the first text is.
    async fn first_text(conn: &RemoteAxConnection) -> f64 {
        let (_, screen) = conn.read_screen(None, false, false, false).await.unwrap();
        let mut texts = screen.elements.iter();
        let first = texts.find(|e| e.label.as_deref() == Some("First"));
        first.unwrap().frame.unwrap().y
    }

    #[tokio::test]
    async fn a_quick_read_follows_a_drag_and_nothing_else() {
        let (conn, phone) = connected(true).await;
        assert_eq!(first_text(&conn).await, 200.0);
        assert_eq!(phone.dumps(), 1);

        phone.show(&AFTER);
        conn.invalidate_cache_after_drag().await;
        assert_eq!(first_text(&conn).await, 500.0);
        assert_eq!(phone.dumps(), 1, "asked about single elements");
        // The check before the next touch reuses it, as it would a whole one.
        let cached = conn
            .read_screen(Some(Duration::from_secs(3)), false, false, false)
            .await
            .unwrap();
        assert_eq!(cached.1.elements.len(), 4);
        assert_eq!(phone.dumps(), 1);

        // A drag that moves nothing may have been taken by something in front.
        conn.invalidate_cache_after_drag().await;
        assert_eq!(first_text(&conn).await, 500.0);
        assert_eq!(phone.dumps(), 2);

        // A tap can lead anywhere, also when a drag follows it.
        phone.show(&BEFORE);
        conn.invalidate_cache().await;
        conn.invalidate_cache_after_drag().await;
        assert_eq!(first_text(&conn).await, 200.0);
        assert_eq!(phone.dumps(), 3);

        // Looking twice gives a whole one the second time.
        assert_eq!(first_text(&conn).await, 200.0);
        assert_eq!(phone.dumps(), 4);

        // Nor does one do for what's beyond the edges, raw, or needs identifiers.
        for (full, beyond, raw) in [(false, true, false), (false, false, true)] {
            let dumps = phone.dumps();
            conn.invalidate_cache_after_drag().await;
            conn.read_screen(None, full, beyond, raw).await.unwrap();
            assert_eq!(phone.dumps(), dumps + 1);
        }
    }

    #[tokio::test]
    async fn a_quick_read_never_shows_an_app_that_is_no_longer_in_front() {
        const OTHER: ObjKey = ObjKey {
            pid: 7,
            object_id: 1,
        };
        // Another app, and a locked phone that says none is in front.
        let fronts: [Says; 2] = [
            |_, _, attribute| (attribute == FRONT).then(|| made_up::element(OTHER)),
            |_, _, attribute| (attribute == FRONT).then_some(KaValue::Null),
        ];
        for front in fronts {
            let (conn, phone) = connected(true).await;
            first_text(&conn).await;
            // The app behind it still answers, and its list has moved.
            phone.show(&AFTER);
            *phone.says.lock().unwrap() = Some(front);
            conn.invalidate_cache_after_drag().await;
            first_text(&conn).await;
            assert_eq!(phone.dumps(), 2, "read the old way");
        }
    }

    #[tokio::test]
    async fn a_phone_that_does_not_say_which_app_is_in_front_is_asked_once() {
        let (conn, phone) = connected(true).await;
        first_text(&conn).await;
        *phone.drops.lock().unwrap() = vec![FRONT; 9];
        for (y, dumps) in [(500.0, 2), (400.0, 2), (300.0, 2)] {
            phone.show(&[(10, "First", y)]);
            conn.invalidate_cache_after_drag().await;
            assert_eq!(first_text(&conn).await, y);
            assert_eq!(phone.dumps(), dumps);
        }
        let st = conn.state.lock().await;
        assert_eq!(st.says_front, Some(false));
    }

    #[tokio::test]
    async fn a_late_answer_is_never_taken_for_a_newer_one() {
        let (conn, phone) = connected(true).await;
        first_text(&conn).await;
        // It keeps its answers from the first drag to itself, and is read the old way.
        phone.mute.store(true, Ordering::SeqCst);
        phone.show(&AFTER);
        conn.invalidate_cache_after_drag().await;
        assert_eq!(first_text(&conn).await, 500.0);
        assert_eq!(phone.dumps(), 2);
        // They come in right before the answers from after the second one.
        phone.mute.store(false, Ordering::SeqCst);
        phone.show(&BEFORE);
        conn.invalidate_cache_after_drag().await;
        assert_eq!(first_text(&conn).await, 200.0);
        assert_eq!(phone.dumps(), 2, "and a quick one is right again");
    }

    #[tokio::test]
    async fn one_unanswered_question_is_asked_again() {
        let (conn, phone) = connected(true).await;
        first_text(&conn).await;
        // The one that's lost never comes, which mustn't confuse the next ones.
        for (y, lost) in [(500.0, 1), (400.0, 0), (300.0, 0)] {
            *phone.drops.lock().unwrap() = vec![ax_tree::ATTR_LABEL; lost];
            phone.show(&[(10, "First", y)]);
            conn.invalidate_cache_after_drag().await;
            assert_eq!(first_text(&conn).await, y);
            assert_eq!(phone.dumps(), 1, "at {y}");
        }
        assert!(phone.drops.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn quick_reads_rest_after_several_without_answers() {
        let (conn, phone) = connected(true).await;
        first_text(&conn).await;
        for (i, y) in [500.0, 400.0, 300.0, 200.0].into_iter().enumerate() {
            // Not the first time, nor the second.
            *phone.drops.lock().unwrap() = vec![ax_tree::ATTR_LABEL; 40];
            phone.show(&[(10, "First", y)]);
            conn.invalidate_cache_after_drag().await;
            assert_eq!(first_text(&conn).await, y);
            assert_eq!(phone.dumps(), 2 + i as u32);
            let asked = phone.drops.lock().unwrap().len() < 40;
            assert_eq!(asked, i < QUICK_TRIES as usize, "after {i}");
        }
        // As if [`QUICK_REST`] were over. One good one, and it counts from the beginning.
        phone.drops.lock().unwrap().clear();
        {
            let mut st = conn.state.lock().await;
            st.rest_until = None;
            st.due.clear();
        }
        phone.show(&AFTER);
        conn.invalidate_cache_after_drag().await;
        assert_eq!(first_text(&conn).await, 500.0);
        assert_eq!(phone.dumps(), 5);
        assert_eq!(conn.state.lock().await.silent, 0);
    }

    #[tokio::test]
    async fn what_whole_dumps_leave_out_stops_no_quick_read_twice() {
        for left_out in [true, false] {
            let (conn, phone) = connected(true).await;
            first_text(&conn).await;
            for (i, y) in [500.0, 400.0].into_iter().enumerate() {
                phone.show(&[(10, "First", y)]);
                {
                    // An element without a text, and one in it that it doesn't call visible.
                    let (box_, inside) = (made_up::key(40), made_up::key(41));
                    let mut on = phone.shows.lock().unwrap();
                    made_up::add(&mut on, made_up::APP, box_, None, 800.0);
                    let hidden = made_up::elements(&[inside]);
                    let attrs = &mut on.touch(box_).attrs;
                    attrs.insert(ax_tree::ATTR_CHILDREN, hidden);
                    if !left_out {
                        on.touch(inside);
                    }
                }
                conn.invalidate_cache_after_drag().await;
                assert_eq!(first_text(&conn).await, y);
                let whole = 2 + if left_out { 0 } else { i as u32 };
                assert_eq!(phone.dumps(), whole);
            }
        }
    }

    #[tokio::test]
    async fn a_whole_dump_of_a_later_screen_proves_nothing_about_an_earlier_one() {
        let (conn, _phone) = connected(true).await;
        for drag in [true, false] {
            conn.state.lock().await.hidden = vec![made_up::key(41)];
            match drag {
                true => conn.invalidate_cache_after_drag().await,
                false => conn.invalidate_cache().await,
            }
            first_text(&conn).await;
            assert_eq!(conn.state.lock().await.leaves_out, None);
        }
    }

    /// How long pictures took since the last reading.
    pub(crate) async fn pictures(conn: &RemoteAxConnection) -> Duration {
        conn.state.lock().await.pictures
    }

    #[tokio::test]
    async fn the_check_before_a_touch_takes_the_look_from_before_a_picture() {
        let secs = Duration::from_secs;
        // How old the last reading is, how much of that pictures took, and whether it will do.
        for (age, pictures, but_pictures, happened, reused) in [
            (4, 2, true, "", true),
            (4, 0, true, "", false),
            (4, 2, false, "", false),
            (12, 11, true, "", false),
            (4, 2, true, "tap", false),
            (4, 2, true, "drag", false),
            (4, 2, true, "another app", false),
            (4, 2, true, "locked", false),
        ] {
            let case = format!("{age} {pictures} {but_pictures} {happened:?}");
            let (conn, phone) = connected(true).await;
            first_text(&conn).await;
            {
                // As if it all had been so long ago.
                let mut st = conn.state.lock().await;
                let ago = Instant::now().checked_sub(secs(age)).unwrap();
                st.read.as_mut().unwrap().1 = ago;
                (st.initial_at, st.whole_at) = (Some(ago), Some(ago));
            }
            conn.pictured(secs(pictures)).await;
            match happened {
                "tap" => conn.invalidate_cache().await,
                "drag" => conn.invalidate_cache_after_drag().await,
                "another app" => {
                    let mut on = phone.shows.lock().unwrap();
                    on.applications[0].pid = 7;
                }
                // The same app, if it was on the home screen.
                "locked" => phone.show(&[(12, "9:41", 200.0)]),
                _ => {}
            }
            let check = AxReadOptions {
                max_age: Some(secs(3)),
                but_pictures,
                ..AxReadOptions::fast_initial_dump(READ_TIMEOUT)
            };
            conn.read_screen_with_options(check).await.unwrap();
            assert_eq!(phone.dumps(), if reused { 1 } else { 2 }, "{case}");
            assert_eq!(conn.state.lock().await.pictures.is_zero(), !reused);
        }
    }

    thread_local! {
        /// The timing lines of the test that runs on this thread.
        static LINES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Keeps them, for the whole test program. One that's only there for a test misses each line that
    /// another test was the first to come by.
    struct Lines;

    impl tracing::Subscriber for Lines {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            metadata.target() == TIMING
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Line(String);
            impl tracing::field::Visit for Line {
                fn record_debug(&mut self, _: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                    self.0 += &format!("{v:?}");
                }
            }
            let mut line = Line(String::new());
            event.record(&mut line);
            LINES.with_borrow_mut(|lines| lines.push(line.0));
        }
    }

    #[tokio::test]
    async fn every_whole_look_says_why_and_nothing_from_the_screen() {
        tracing::subscriber::set_global_default(Lines).unwrap();
        tracing::callsite::rebuild_interest_cache();
        let (mut conn, phone) = connected(true).await;
        let look = async |conn: &RemoteAxConnection, full, beyond| {
            let before = LINES.with_borrow(Vec::len);
            conn.read_screen(None, full, beyond, false).await.unwrap();
            LINES.with_borrow(|lines| lines[before..].to_vec())
        };
        let whys = [
            look(&conn, false, false).await,
            look(&conn, false, false).await,
            look(&conn, true, false).await,
            look(&conn, false, true).await,
            {
                conn.invalidate_cache_after_drag().await;
                look(&conn, false, false).await
            },
            {
                conn.quick = false;
                look(&conn, false, false).await
            },
        ];
        for (said, why) in whys.iter().zip([
            "nothing read since the last action",
            "no drag since the last reading",
            "everything was asked for",
            "more than the screen was asked for",
            "nothing moved",
            "quick looks are off",
        ]) {
            let whole = said.iter().find(|l| l.starts_with("look whole after "));
            assert!(whole.is_some_and(|l| l.ends_with(why)), "{why}: {said:?}");
            let list = said.last().unwrap();
            assert!(
                list.starts_with("whole list ") && list.ends_with(" elements"),
                "{said:?}"
            );
        }
        // And one that isn't whole.
        conn.quick = true;
        phone.show(&AFTER);
        conn.invalidate_cache_after_drag().await;
        let said = look(&conn, false, false).await;
        assert!(said.last().unwrap().starts_with("look quick "), "{said:?}");
        let all = LINES.with_borrow(|lines| lines.join("\n"));
        for word in ["First", "Second", "Someone", "Messages"] {
            assert!(!all.contains(word), "{all}");
        }
    }

    #[tokio::test]
    async fn an_empty_screen_is_never_taken_from_the_cache() {
        let (conn, phone) = connected(true).await;
        let look = || conn.read_screen(Some(Duration::from_secs(3)), false, false, false);
        *phone.shows.lock().unwrap() = made_up::bare();
        for dumps in 1..=3 {
            assert_eq!(look().await.unwrap().1.elements.len(), 1, "only the app");
            assert_eq!(phone.dumps(), dumps);
        }
        phone.show(&BEFORE);
        for _ in 0..2 {
            assert_eq!(look().await.unwrap().1.elements.len(), 4);
            assert_eq!(phone.dumps(), 4, "one with something on it is");
        }
    }

    #[tokio::test]
    async fn without_the_variable_every_read_is_a_whole_dump() {
        let (conn, phone) = connected(false).await;
        first_text(&conn).await;
        phone.show(&AFTER);
        conn.invalidate_cache_after_drag().await;
        assert_eq!(first_text(&conn).await, 500.0);
        assert_eq!(phone.dumps(), 2);
    }

    #[test]
    fn a_quick_read_needs_a_recent_whole_dump_of_the_same_app() {
        let now = Instant::now();
        let dump = Arc::new(made_up::chat(&BEFORE));
        let good = || AxState {
            initial: Some(Arc::clone(&dump)),
            whole_at: Some(now),
            read: Some((Arc::clone(&dump), now)),
            dragged: true,
            ..AxState::default()
        };
        assert!(good().quick_after(now).is_ok());
        // It can be old where the phone says which app is in front, and not where it doesn't.
        let later = now + Duration::from_secs(25);
        assert!(good().quick_after(later).is_ok());
        assert!(good().quick_after(now + QUICK_TRUST * 2).is_err());
        let mut st = good();
        st.says_front = Some(false);
        assert!(st.quick_after(now).is_ok());
        assert!(st.quick_after(later).is_err());

        // The phone sent one by itself, with something else in front.
        let mut other = made_up::chat(&BEFORE);
        other.applications.push(ObjKey {
            pid: 7,
            object_id: 7,
        });
        let mut st = good();
        accept_initial_dump(&mut st, other, now);
        assert_eq!(st.quick_after(now).unwrap_err(), "another app");

        let mut st = good();
        st.rest_until = Some(now + QUICK_REST);
        assert!(st.quick_after(now).is_err());
        assert!(st.quick_after(now + QUICK_REST).is_ok());
    }

    #[test]
    fn answers_belong_to_questions_in_the_order_they_were_asked() {
        let now = Instant::now();
        let q = (made_up::HEADER, ax_tree::ATTR_LABEL);
        let answer = |n: i64| AxAnswer {
            key: Some(q.0),
            attribute: q.1,
            value: KaValue::Int(n),
            error: 0,
            request: 2,
        };
        let got = |st: &AxState| st.open[&q].answer.as_ref().and_then(KaValue::as_i64);
        let mut st = AxState::default();
        assert!(st.answer_open(answer(0)).is_some(), "someone else's");

        // Asked twice in one round: the first that comes will do.
        st.asking(&[q], false, now);
        st.asking(&[q], true, now);
        assert!(st.answer_open(answer(1)).is_none());
        assert_eq!(got(&st), Some(1));
        // The other one comes in the next round, before that one's own.
        st.asking(&[q], false, now);
        assert!(st.answer_open(answer(2)).is_none());
        assert_eq!(got(&st), None);
        assert!(st.answer_open(answer(3)).is_none());
        assert_eq!(got(&st), Some(3));
        assert!(st.answer_open(answer(4)).is_some(), "that was the last");

        // One that never came isn't waited for for ever.
        st.asking(&[q], false, now);
        st.asking(&[q], false, now + QUICK_REST);
        assert!(st.answer_open(answer(5)).is_none());
        assert_eq!(got(&st), Some(5));
    }
}
