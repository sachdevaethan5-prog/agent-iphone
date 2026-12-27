// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 sachdevaethan5-prog
//
// Not part of agent-iphone 0.4.31. Added on 2026-12-24.

//! The phone's picture as it happens, for a window the owner uses it in. Once it's open it doesn't
//! need the session, so reading the screen for something else doesn't hold it up.

use std::time::{Duration, Instant};

use idevice::services::core_device::HevcDepacketizer;
use tracing::debug;

use crate::display_stream::{KeyframeAsk, LiveHevcFrame, ON_DEMAND_KEYFRAME_COOLDOWN};
use crate::error::{ProtocolError, ProtocolResult};
use crate::hands::HandsDoor;
use crate::mp4::{ParameterSets, is_keyframe_nal, nal_type, split_annex_b_nals};
use crate::session::ProtocolSession;
use crate::verified_input::HidWarmupPolicy;

/// Without a whole picture after this long, it's asked for once more: the question can get lost too, and
/// so can a piece of the answer.
const WHOLE_AGAIN: Duration = Duration::from_millis(300);
/// How long the phone may take to say how big its screen is. Its first picture takes longer.
const SCREEN: Duration = Duration::from_millis(500);
/// No picture for longer than this is worth a line in the notes on time ([`crate::TIMING`]).
pub const STALL: Duration = Duration::from_millis(250);

/// Puts pictures together from the phone's packets, each one complete.
///
/// They come through a TCP connection, so they're always in order, and one that's missing won't come any
/// more. (`HevcDepacketizer` by itself waits for 128 others first, which can be more than a second.)
/// Every picture after that builds on the missing one, until there's a whole one again. So none is given
/// out before that, and the whole one is asked for until it's there.
#[derive(Default)]
pub(crate) struct PictureFeed {
    parts: HevcDepacketizer,
    /// What came in front of a picture (its parameters) as a packet of its own.
    front: Vec<u8>,
    next: Option<u16>,
    /// The phone's time of the picture that's being put together.
    time: Option<u32>,
    /// Since when a whole picture is needed.
    broken: Option<Instant>,
    asked: Option<Instant>,
    /// The last report on its clock: its own time in seconds, and what the packets' clock said.
    report: Option<(f64, u32)>,
    since: Since,
}

/// What happened since the last picture that was given out, and when that was.
#[derive(Default)]
struct Since {
    shown: Option<(Instant, u32)>,
    heard: Option<Instant>,
    silence: Duration,
    lost: u32,
    asks: u32,
}

impl PictureFeed {
    /// The pictures this packet completes, with the phone's time of each. `last` is its mark for the last
    /// packet of a picture.
    pub(crate) fn packet(
        &mut self,
        seq: u16,
        time: u32,
        last: bool,
        payload: &[u8],
        now: Instant,
    ) -> Vec<(u32, Vec<u8>)> {
        let quiet = self
            .since
            .heard
            .replace(now)
            .map_or(Duration::ZERO, |h| now - h);
        self.since.silence = self.since.silence.max(quiet);
        let missing = seq.wrapping_sub(self.next.unwrap_or(seq));
        if missing >= 0x8000 {
            return Vec::new();
        }
        if missing > 0 {
            self.since.lost += u32::from(missing);
            self.start_over(now);
        }
        self.next = Some(seq.wrapping_add(1));
        let mut done = Vec::new();
        if let Some(before) = self.time.replace(time).filter(|t| *t != time) {
            done.extend(self.take(before, now));
        }
        self.parts.push(seq, time, payload);
        if last {
            done.extend(self.take(time, now));
        }
        done
    }

    /// Forget what isn't complete, and go on with the next whole picture.
    pub(crate) fn start_over(&mut self, now: Instant) {
        self.parts = HevcDepacketizer::new();
        self.time = None;
        self.broken.get_or_insert(now);
        self.asked = self
            .asked
            .filter(|a| now - *a < ON_DEMAND_KEYFRAME_COOLDOWN);
    }

    /// Whether the phone has to be asked for a whole picture now.
    pub(crate) fn asks(&mut self, now: Instant) -> bool {
        let ask = self.broken.is_some() && self.asked.is_none_or(|a| now - a >= WHOLE_AGAIN);
        if ask {
            self.asked = Some(now);
            self.since.asks += 1;
        }
        ask
    }

    pub(crate) fn is_broken(&self) -> bool {
        self.broken.is_some()
    }

    fn take(&mut self, time: u32, now: Instant) -> Option<(u32, Vec<u8>)> {
        let mut picture = std::mem::take(&mut self.front);
        picture.extend(self.parts.take_output());
        let slices = split_annex_b_nals(&picture).into_iter();
        let mut slices = slices.filter(|n| n.len() > 2 && nal_type(n) < 32);
        let Some(first) = slices.next() else {
            self.front = picture;
            return None;
        };
        // The slice that begins a picture says so. Without that one, a piece in front was lost.
        let whole = first[2] & 0x80 != 0 && is_keyframe_nal(nal_type(first));
        if self.broken.is_some() && !whole {
            return None;
        }
        if let Some(why) = self.stall(time, now) {
            debug!(target: crate::TIMING, "{why}");
        }
        self.broken = None;
        self.since = Since {
            shown: Some((now, time)),
            heard: self.since.heard,
            ..Since::default()
        };
        Some((time, picture))
    }

    /// Why this picture took so long, if it did.
    fn stall(&self, time: u32, now: Instant) -> Option<String> {
        let (at, before) = self.since.shown?;
        let took = (now - at).as_millis();
        if now - at < STALL {
            return None;
        }
        let Since {
            silence,
            lost,
            asks,
            ..
        } = self.since;
        let mut why = format!(
            "stall {took} ms: nothing came for {} ms",
            silence.as_millis()
        );
        why += &format!(", its clock went {} on", time.wrapping_sub(before));
        if let Some(broken) = self.broken {
            let waited = (now - broken).as_millis();
            why += &format!(", {lost} packets lost, {waited} ms and {asks} asks until a whole one");
        }
        Some(why)
    }

    /// The phone's report on its clock (RTCP sender report): its own time beside the packets' clock.
    pub(crate) fn report(&mut self, packet: &[u8]) {
        let word = |i: usize| Some(u32::from_be_bytes(packet.get(i..i + 4)?.try_into().ok()?));
        let (Some(200), Some(secs), Some(part), Some(ticks)) =
            (packet.get(1), word(8), word(12), word(16))
        else {
            return;
        };
        let time = f64::from(secs) + f64::from(part) / 4_294_967_296.0;
        if let Some((then, before)) = self.report.replace((time, ticks))
            && time > then
        {
            // Every picture is 400 on, however long after the last one it was made. So this says how many
            // the phone really made, and nothing about a single one.
            let clock = f64::from(ticks.wrapping_sub(before)) / (time - then);
            debug!(target: crate::TIMING, "clock {clock:.0} a second over {:.0} ms", (time - then) * 1000.0);
        }
    }
}

pub struct LiveTap {
    /// The newest whole picture, if there is one already. The frames that follow it may be gone.
    pub latest: Option<LiveHevcFrame>,
    /// Closed when the stream is.
    pub frames: tokio::sync::broadcast::Receiver<LiveHevcFrame>,
    pub keyframe: KeyframeAsk,
    /// The screen's own pixels, if the phone has said them.
    pub screen: Option<(u32, u32)>,
    /// None for a made-up phone.
    pub hands: Option<HandsDoor>,
}

/// How much of a picture of the `stream` is the phone's screen, from the top left corner on, turned the
/// way the picture is. The rest is a strip the phone adds at the right and at the bottom: a screen of
/// 1320 by 2868 comes as 1328 by 2896. `None` if a stream of that size can't be showing it.
pub fn screen_in(stream: (u32, u32), screen: (u32, u32)) -> Option<(u32, u32)> {
    let (short, long) = (screen.0.min(screen.1), screen.0.max(screen.1));
    let turned = match stream.0 > stream.1 {
        true => (long, short),
        false => (short, long),
    };
    let fits = |all: u32, part: u32| all.checked_sub(part).is_some_and(|more| more * 50 <= part);
    (fits(stream.0, turned.0) && fits(stream.1, turned.1)).then_some(turned)
}

impl ProtocolSession {
    /// Open the stream, or join the one that's open.
    pub async fn open_live(&mut self) -> ProtocolResult<LiveTap> {
        self.drop_dead_gate().await;
        // Touch needs a moment after the stream starts. The picture doesn't.
        let warm = HidWarmupPolicy {
            first_rtp_timeout: Duration::ZERO,
            post_rtp_settle: Duration::ZERO,
            fallback_settle: Duration::ZERO,
            ..self.warmup_policy
        };
        let usual = std::mem::replace(&mut self.warmup_policy, warm);
        let opened = self.ensure_live_media_tap(true).await;
        self.warmup_policy = usual;
        opened?;
        let gate = self.hid_gate.as_ref().ok_or_else(|| {
            ProtocolError::Unsupported("the screen is being recorded to a file".into())
        })?;
        let (latest, frames) = gate.subscribe_video();
        let keyframe = gate.keyframe_ask();
        if self.screen.is_none()
            && tokio::time::timeout(SCREEN, self.probe_backlight())
                .await
                .is_err()
        {
            // Its answer may still come, and would be taken for that to the next question.
            self.device_info_client = None;
        }
        Ok(LiveTap {
            latest,
            frames,
            keyframe,
            screen: self.screen,
            hands: Some(self.hands_door()),
        })
    }
}

impl LiveHevcFrame {
    /// What a browser's decoder calls this kind of video, like `hev1.1.6.L153.B0`, with its width and
    /// height. Only a whole picture says.
    pub fn kind(&self) -> Option<(String, u16, u16)> {
        let i = ParameterSets::from_nals(split_annex_b_nals(&self.annex_b))?.info;
        let space = ["", "A", "B", "C"][usize::from(i.profile_space & 3)];
        let tier = if i.tier_flag == 0 { 'L' } else { 'H' };
        let mut kind = format!(
            "hev1.{space}{}.{:X}.{tier}{}",
            i.profile_idc,
            i.profile_compatibility_flags.reverse_bits(),
            i.level_idc
        );
        let flags = i.constraint_indicator_flags.to_be_bytes();
        let last = flags[2..].iter().rposition(|b| *b != 0).unwrap_or(0);
        for b in &flags[2..=2 + last] {
            kind += &format!(".{b:X}");
        }
        Some((kind, i.width, i.height))
    }
}

/// The frames of an HEVC file (Annex B) with one slice each, for the made-up phone.
pub fn made_up_video(file: &[u8]) -> Vec<LiveHevcFrame> {
    let (mut video, mut head) = (Vec::new(), Vec::new());
    for nal in split_annex_b_nals(file)
        .into_iter()
        .filter(|n| n.len() >= 2)
    {
        head.extend_from_slice(&[0, 0, 0, 1]);
        head.extend_from_slice(nal);
        // Below 32 it's a picture. Above are the parameters and notes in front of one.
        if nal_type(nal) < 32 {
            video.push(LiveHevcFrame {
                seq: 0,
                rtp_timestamp: 0,
                is_keyframe: is_keyframe_nal(nal_type(nal)),
                width: None,
                height: None,
                annex_b: std::mem::take(&mut head),
            });
        }
    }
    video
}

/// Play it over and over, 120 frames a second like the phone, by its clock.
pub async fn play(video: Vec<LiveHevcFrame>, to: tokio::sync::broadcast::Sender<LiveHevcFrame>) {
    let mut beat = tokio::time::interval(Duration::from_micros(8_333));
    for (seq, frame) in (1u64..).zip(video.iter().cycle()) {
        beat.tick().await;
        let _ = to.send(LiveHevcFrame {
            seq,
            rtp_timestamp: (seq * 400) as u32,
            ..frame.clone()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_screen_is_the_part_of_the_picture_without_the_strip() {
        let screen = (1320, 2868);
        assert_eq!(screen_in((1328, 2896), screen), Some(screen));
        assert_eq!(screen_in(screen, screen), Some(screen));
        assert_eq!(screen_in((2896, 1328), screen), Some((2868, 1320)));
        // The phone may say its own size turned too.
        assert_eq!(screen_in((1328, 2896), (2868, 1320)), Some(screen));
        for other in [(1328, 2926), (1347, 2868), (1312, 2868), (664, 1448)] {
            assert_eq!(screen_in(other, screen), None, "{other:?}");
        }
    }

    /// One slice: 19 is of a whole picture, 1 of another. `first` begins a picture.
    fn slice(kind: u8, first: bool) -> Vec<u8> {
        vec![kind << 1, 1, if first { 0x80 } else { 0 }, 7]
    }

    #[test]
    fn a_lost_packet_costs_no_more_than_the_next_whole_picture_takes() {
        let mut feed = PictureFeed::default();
        let begin = Instant::now();
        let at = |ms| begin + Duration::from_millis(ms);
        let whole = |feed: &mut PictureFeed, seq, ms| {
            feed.packet(seq, seq.into(), true, &slice(19, true), at(ms))
                .len()
        };
        let next = |feed: &mut PictureFeed, seq, ms| {
            feed.packet(seq, seq.into(), true, &slice(1, true), at(ms))
                .len()
        };
        assert_eq!(whole(&mut feed, 65_534, 0), 1);
        assert_eq!(next(&mut feed, 65_535, 8), 1);
        assert!(!feed.asks(at(8)));

        // 0 is lost. What builds on it isn't shown, and a whole one is asked for at once.
        assert_eq!(next(&mut feed, 1, 24), 0);
        assert!(feed.is_broken() && feed.asks(at(24)) && !feed.asks(at(40)));
        assert_eq!(next(&mut feed, 2, 40), 0);
        // The question or the answer got lost.
        assert!(!feed.asks(at(300)) && feed.asks(at(324)));
        assert_eq!(whole(&mut feed, 3, 400), 1);
        assert!(!feed.is_broken() && !feed.asks(at(2000)));
        assert_eq!(next(&mut feed, 4, 408), 1);
        // One that comes twice, or late.
        assert_eq!(next(&mut feed, 0, 409) + next(&mut feed, 4, 409), 0);
        assert_eq!(next(&mut feed, 5, 416), 1);
    }

    #[test]
    fn a_picture_is_given_out_once_and_only_complete() {
        let mut feed = PictureFeed::default();
        let now = Instant::now();
        // Two slices are one picture.
        assert!(feed.packet(1, 10, false, &slice(19, true), now).is_empty());
        let one = feed.packet(2, 10, true, &slice(19, false), now);
        assert_eq!((one.len(), one[0].0), (1, 10));
        assert_eq!(
            split_annex_b_nals(&one[0].1)
                .iter()
                .filter(|n| nal_type(n) == 19)
                .count(),
            2
        );
        // The mark at the end is missing: the next one's first packet ends it.
        assert!(feed.packet(3, 20, false, &slice(1, true), now).is_empty());
        let both = feed.packet(4, 30, true, &slice(1, true), now);
        assert_eq!(both.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [20, 30]);
        // The first half of a whole one is lost: the other half isn't one.
        assert!(feed.packet(6, 40, true, &slice(19, false), now).is_empty());
        assert!(feed.is_broken());
        assert_eq!(feed.packet(7, 50, true, &slice(19, true), now).len(), 1);
        // Its parameters, marked as if they were a picture.
        assert!(feed.packet(8, 60, true, &slice(33, false), now).is_empty());
        let with = feed.packet(9, 60, true, &slice(19, true), now);
        assert!(
            split_annex_b_nals(&with[0].1)
                .iter()
                .any(|n| nal_type(n) == 33)
        );
    }

    #[test]
    fn a_stall_says_what_it_was() {
        let mut feed = PictureFeed::default();
        let begin = Instant::now();
        let at = |ms| begin + Duration::from_millis(ms);
        let report = |secs: u32, ticks: u32| {
            let words = [0x80C8_0006, 1, secs, 0, ticks, 0, 0];
            words
                .iter()
                .flat_map(|w: &u32| w.to_be_bytes())
                .collect::<Vec<u8>>()
        };
        feed.report(&report(100, 5000));
        feed.report(&report(102, 101_000));
        feed.packet(1, 0, true, &slice(19, true), at(0));
        feed.packet(2, 400, true, &slice(1, true), at(8));
        assert_eq!(feed.stall(800, at(200)), None);
        // Nothing came for a while, and then some of it was missing.
        feed.packet(5, 24_400, true, &slice(1, true), at(608));
        assert!(feed.asks(at(608)));
        assert_eq!(
            feed.stall(28_400, at(708)).unwrap(),
            "stall 700 ms: nothing came for 600 ms, its clock went 28000 on, 2 packets lost, 100 ms and 1 asks until a whole one"
        );
    }
}
