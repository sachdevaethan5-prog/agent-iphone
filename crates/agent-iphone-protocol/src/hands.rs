// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 sachdevaethan5-prog
//
// Not part of agent-iphone 0.4.31. Added on 2026-12-24.

//! The owner's own finger and keys, as they happen, for the window they use their phone in. They have
//! connections of their own, opened without the session ([`HandsDoor`]), so they never wait for whoever
//! reads the screen. The phone only takes them while its picture is being sent (`live.rs`).

use std::time::Duration;

use idevice::ReadWrite;
use idevice::rsd::RsdHandshake;
use idevice::services::core_device::{
    ButtonState, DigitizerEdge, DigitizerEventType, DigitizerTarget, IndigoHidClient,
    MainKeyboardService, TouchscreenContact, UniversalHidServiceClient,
};

use crate::error::{ProtocolError, ProtocolResult};
use crate::hid_keys::{
    HardwareButton, INDIGO_KEEP_AWAKE_USAGE_CODE, INDIGO_KEEP_AWAKE_USAGE_PAGE, MOD_LEFT_GUI,
};
use crate::session::{
    Laps, PhonePasteboard, ProtocolSession, TouchTransport, TunnelTransport, open_pasteboard,
};
use crate::verified_input::RECOMMENDED_PASTE_SETTLE_DELAY;

/// The longest a touch or a key may take to leave. They need no answer, so a slower one is a
/// connection that's gone.
const SEND: Duration = Duration::from_secs(1);
/// Taking the keyboard away, and everything about the clipboard, does need one.
const ASK: Duration = Duration::from_secs(5);
/// A touch that starts this close to an edge is told to the phone as coming from outside of it, which
/// is what the way back, the way home and Control Centre listen for. As a share of the screen.
const EDGE: f64 = 0.012;
/// The key V.
const V: u16 = 0x19;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finger {
    Down,
    Move,
    Up,
}

/// What an owner does to a phone: the real one, or a made-up one in tests.
#[async_trait::async_trait]
pub trait Hands: Send {
    /// One finger, or two. 0 to 1 of the phone's screen, held upright.
    async fn touch(&mut self, what: Finger, at: &[(f64, f64)]) -> ProtocolResult<()>;
    /// A key, down and up again. The phone's own keyboard is gone from the first one until
    /// [`Self::keyboard_away`].
    async fn key(&mut self, modifiers: &[u16], usage: u16) -> ProtocolResult<()>;
    async fn button(&mut self, which: HardwareButton) -> ProtocolResult<()>;
    /// Put `text` on the phone's clipboard and paste it. With `give_back`, what was on it before comes
    /// back.
    async fn paste(&mut self, text: &str, give_back: bool) -> ProtocolResult<()>;
    async fn keyboard_away(&mut self) -> ProtocolResult<()>;
    /// The screen doesn't go dark for a while.
    async fn awake(&mut self) -> ProtocolResult<()>;
}

type Wire = Box<dyn ReadWrite + 'static>;

/// All it takes to open them. The session, which has this, can be busy reading the screen for seconds.
#[derive(Clone)]
pub struct HandsDoor {
    pub(crate) tunnel: TunnelTransport,
    pub(crate) handshake: RsdHandshake,
    pub(crate) timeout: Duration,
    /// Which of the two takes touches.
    pub(crate) touch: TouchTransport,
    /// How long the phone takes to notice a new keyboard.
    pub(crate) attach: Duration,
}

impl HandsDoor {
    pub async fn open(self) -> ProtocolResult<Box<dyn Hands>> {
        let mut laps = Laps::start();
        let (mut one, mut other) = (self.clone(), self.clone());
        let (indigo, hid) = tokio::join!(
            one.tunnel
                .connect_service_with_timeout(&mut one.handshake, one.timeout),
            other
                .tunnel
                .connect_service_with_timeout(&mut other.handshake, other.timeout),
        );
        let indigo = match (indigo, self.touch) {
            (Ok(indigo), _) => Some(indigo),
            // Touches still work without it, only the buttons don't.
            (Err(_), TouchTransport::Universal) => None,
            (Err(e), _) => return Err(e),
        };
        laps.done("finger ready");
        Ok(Box::new(PhoneHands {
            door: self,
            indigo,
            hid: hid?,
            keyboard: None,
            clipboard: None,
            edge: DigitizerEdge::None,
        }))
    }
}

struct PhoneHands {
    door: HandsDoor,
    indigo: Option<IndigoHidClient<Wire>>,
    hid: UniversalHidServiceClient<Wire>,
    keyboard: Option<MainKeyboardService>,
    /// Opened for the first text that needs it.
    clipboard: Option<PhonePasteboard>,
    edge: DigitizerEdge,
}

fn edge((x, y): (f64, f64)) -> DigitizerEdge {
    if y > 1.0 - EDGE {
        DigitizerEdge::Bottom
    } else if y < EDGE {
        DigitizerEdge::Top
    } else if x < EDGE {
        DigitizerEdge::Left
    } else if x > 1.0 - EDGE {
        DigitizerEdge::Right
    } else {
        DigitizerEdge::None
    }
}

async fn soon<T, E>(
    limit: Duration,
    what: &str,
    sent: impl Future<Output = Result<T, E>>,
) -> ProtocolResult<T>
where
    ProtocolError: From<E>,
{
    match tokio::time::timeout(limit, sent).await {
        Ok(done) => Ok(done?),
        Err(_) => Err(ProtocolError::Timeout(format!(
            "{what} didn't leave in time"
        ))),
    }
}

impl PhoneHands {
    fn indigo(&mut self) -> ProtocolResult<&mut IndigoHidClient<Wire>> {
        self.indigo
            .as_mut()
            .ok_or_else(|| ProtocolError::Unsupported("this iPhone takes no buttons".into()))
    }

    async fn chord(&mut self, modifiers: &[u16], usage: u16) -> ProtocolResult<()> {
        if self.keyboard.is_none() {
            let made = soon(ASK, "the keyboard", async {
                self.hid.create_main_keyboard().await.map_err(|e| {
                    ProtocolError::Connection(format!("create_main_keyboard failed: {e}"))
                })
            });
            self.keyboard = Some(made.await?);
            tokio::time::sleep(self.door.attach).await;
        }
        let keyboard = self.keyboard.as_mut().expect("just made");
        soon(
            SEND,
            "a key",
            ProtocolSession::send_main_keyboard_chord(&mut self.hid, keyboard, modifiers, usage),
        )
        .await
    }
}

#[async_trait::async_trait]
impl Hands for PhoneHands {
    async fn touch(&mut self, what: Finger, at: &[(f64, f64)]) -> ProtocolResult<()> {
        let Some(&first) = at.first() else {
            return Ok(());
        };
        if self.door.touch == TouchTransport::Indigo {
            if what == Finger::Down {
                self.edge = if at.len() == 1 {
                    edge(first)
                } else {
                    DigitizerEdge::None
                };
            }
            let (second, edge) = (at.get(1).copied(), self.edge);
            let what = match what {
                Finger::Down => DigitizerEventType::Start,
                Finger::Move => DigitizerEventType::Position,
                Finger::Up => DigitizerEventType::End,
            };
            let to = self.indigo()?;
            let sent = to.send_digitizer(first, second, what, edge, DigitizerTarget::MainScreen);
            return soon(SEND, "a touch", sent).await;
        }
        let full = f64::from(u16::MAX);
        // 2 is the finger the rest of this program uses.
        let contacts: Vec<_> = (2u8..)
            .zip(at)
            .map(|(identity, &(x, y))| TouchscreenContact {
                identity,
                touching: what != Finger::Up,
                x: (x * full) as u16,
                y: (y * full) as u16,
            })
            .collect();
        soon(SEND, "a touch", self.hid.send_multitouch(&contacts, None)).await
    }

    async fn key(&mut self, modifiers: &[u16], usage: u16) -> ProtocolResult<()> {
        self.chord(modifiers, usage).await
    }

    async fn button(&mut self, which: HardwareButton) -> ProtocolResult<()> {
        let held = Duration::from_millis(which.default_press_ms());
        let usages = which.hid_usage_sequence();
        let to = self.indigo()?;
        soon(held + SEND, "a button", async {
            for &(page, usage) in &usages {
                to.send_button(page.into(), usage.into(), ButtonState::Down)
                    .await?;
            }
            tokio::time::sleep(held).await;
            for &(page, usage) in usages.iter().rev() {
                to.send_button(page.into(), usage.into(), ButtonState::Up)
                    .await?;
            }
            Ok::<_, idevice::IdeviceError>(())
        })
        .await
    }

    async fn paste(&mut self, text: &str, give_back: bool) -> ProtocolResult<()> {
        if self.clipboard.is_none() {
            let mut to = self.door.clone();
            let opened = open_pasteboard(&mut to.tunnel, &mut to.handshake, to.timeout).await?;
            self.clipboard = Some(opened);
        }
        let clipboard = self.clipboard.clone().expect("just opened");
        let before = match give_back {
            true => Some(soon(ASK, "the clipboard", clipboard.read_full_backup()).await?),
            false => None,
        };
        let put = soon(ASK, "the clipboard", clipboard.set_and_verify(text)).await;
        let pasted = match put {
            Ok(put) if put.matched => self.chord(&[MOD_LEFT_GUI], V).await,
            Ok(_) => Err(ProtocolError::Connection(
                "the phone's clipboard has something else on it".into(),
            )),
            Err(e) => Err(e),
        };
        // The app takes it from the clipboard a moment after the key.
        tokio::time::sleep(RECOMMENDED_PASTE_SETTLE_DELAY).await;
        if let Some(before) = before {
            let empty = before.items.is_empty() && before.text.as_deref().unwrap_or("").is_empty();
            let back = async {
                match empty {
                    true => clipboard.clear_and_verify().await,
                    false => clipboard.restore_backup_and_verify(&before).await,
                }
            };
            soon(ASK, "the clipboard", back).await?;
        }
        pasted
    }

    async fn keyboard_away(&mut self) -> ProtocolResult<()> {
        let Some(mut keyboard) = self.keyboard.take() else {
            return Ok(());
        };
        soon(ASK, "the keyboard", async {
            self.hid
                .remove_main_keyboard(&mut keyboard)
                .await
                .map_err(|e| ProtocolError::Connection(format!("remove_main_keyboard failed: {e}")))
        })
        .await
        .map(|_| ())
    }

    async fn awake(&mut self) -> ProtocolResult<()> {
        let (page, usage) = (INDIGO_KEEP_AWAKE_USAGE_PAGE, INDIGO_KEEP_AWAKE_USAGE_CODE);
        let to = self.indigo()?;
        soon(SEND, "staying awake", async {
            to.send_button(page, usage, ButtonState::Down).await?;
            to.send_button(page, usage, ButtonState::Up).await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_touch_right_at_an_edge_comes_from_outside() {
        assert_eq!(edge((0.5, 0.999)), DigitizerEdge::Bottom);
        assert_eq!(edge((0.5, 0.001)), DigitizerEdge::Top);
        assert_eq!(edge((0.002, 0.5)), DigitizerEdge::Left);
        assert_eq!(edge((0.998, 0.5)), DigitizerEdge::Right);
        // The bar at the bottom of an app and the clock at the top are just touched.
        for at in [(0.5, 0.95), (0.1, 0.03), (0.03, 0.5), (0.5, 0.5)] {
            assert_eq!(edge(at), DigitizerEdge::None, "{at:?}");
        }
    }
}
