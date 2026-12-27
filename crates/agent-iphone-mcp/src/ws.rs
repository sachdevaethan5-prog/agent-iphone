// Changed on 2026-12-24 by sachdevaethan5-prog, from agent-iphone 0.4.31: these were part of
// `agent-iphone-cli/src/mirror.rs`. `read_ws_text` and `write_ws_text` are new.

//! The few pieces of RFC 6455 that a WebSocket on this computer needs.

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Write a single unmasked server->client RFC 6455 binary WebSocket frame (opcode `0x2`).
pub async fn write_ws_binary_frame(
    stream: &mut (impl AsyncWrite + Unpin),
    payload: &[u8],
) -> std::io::Result<()> {
    write_ws(stream, 0x82, payload).await // FIN=1, opcode=2 (binary)
}

pub async fn write_ws_text(
    stream: &mut (impl AsyncWrite + Unpin),
    text: &str,
) -> std::io::Result<()> {
    write_ws(stream, 0x81, text.as_bytes()).await
}

async fn write_ws(
    stream: &mut (impl AsyncWrite + Unpin),
    first: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut header = Vec::with_capacity(10);
    header.push(first);
    let len = payload.len();
    if len <= 125 {
        header.push(len as u8);
    } else if len <= 65535 {
        header.push(126u8);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(127u8);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }
    stream.write_all(&header).await?;
    stream.write_all(payload).await?;
    stream.flush().await
}

/// Compute RFC 6455 `Sec-WebSocket-Accept` from `Sec-WebSocket-Key`.
pub fn compute_ws_accept_key(key: &str) -> String {
    const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    let mut input = Vec::with_capacity(key.len() + GUID.len());
    input.extend_from_slice(key.trim().as_bytes());
    input.extend_from_slice(GUID.as_bytes());
    let digest = sha1_digest(&input);
    B64.encode(digest)
}

/// Pure safe Rust SHA-1 (FIPS 180-4) used exclusively for the RFC 6455 WebSocket handshake.
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    // `msg` is padded to a multiple of 64 above, so the remainder is empty.
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let off = i * 4;
            *word =
                u32::from_be_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

/// The next whole text message from the page, or `None` once it's over: the page said goodbye, is
/// gone, or sent something no page of ours sends.
pub async fn read_ws_text(stream: &mut (impl AsyncRead + Unpin), longest: usize) -> Option<String> {
    loop {
        let mut head = [0u8; 2];
        stream.read_exact(&mut head).await.ok()?;
        // Pages always mask, and never split something this short.
        if head[0] & 0x80 == 0 || head[1] & 0x80 == 0 {
            return None;
        }
        let len = match head[1] & 0x7F {
            126 => usize::from(stream.read_u16().await.ok()?),
            127 => usize::try_from(stream.read_u64().await.ok()?).ok()?,
            n => usize::from(n),
        };
        if len > longest {
            return None;
        }
        let mut mask = [0u8; 4];
        stream.read_exact(&mut mask).await.ok()?;
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).await.ok()?;
        for (b, m) in body.iter_mut().zip(mask.iter().cycle()) {
            *b ^= m;
        }
        match head[0] & 0x0F {
            1 => return String::from_utf8(body).ok(),
            // Ping and pong: a page can't send either itself, and this end never asks.
            9 | 10 => {}
            _ => return None,
        }
    }
}
