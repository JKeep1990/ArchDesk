//! Service <-> helper IPC (M5): length-prefixed messages over a pair of
//! anonymous pipes inherited by the helper (no name, so no pipe ACL to get
//! wrong; only the service holds the other ends). Peer-protocol payloads
//! (mouse, keys, cursor, screens, capture state) are prost-encoded.
//!
//! Frame: `u32 LE length` (type byte + payload) | `u8 type` | payload.

use std::io::{self, Read, Write};

use archdesk_proto::peer;
use archdesk_session::xfer::{ClipData, ClipSnapshot};
use prost::Message;

/// Upper bound for one message (an encoded key frame is far smaller).
pub const MAX_MSG: usize = 32 * 1024 * 1024;

/// Capture/encode parameters for [`ToHelper::Open`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OpenParams {
    /// 0 = H.264, 1 = tile.
    pub codec: u8,
    /// 0 = auto, 1 = hardware, 2 = software.
    pub encoder: u8,
    pub fps: u32,
    pub kbps: u32,
    /// 0 = native.
    pub max_height: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ToHelper {
    Open(OpenParams),
    Bitrate(u32),
    Fps(u32),
    Key,
    Monitor(u32),
    Scale(u32),
    Mouse(peer::MouseEvent),
    KeyEvent(peer::KeyEvent),
    Special(i32),
    /// `TextInput` (cap `input.text.v1`): text typed as Unicode key events.
    Text(String),
    ReleaseAll,
    /// Session indicator for the logged-on user.
    Indicator {
        peer: String,
        notify: bool,
        curtain: bool,
    },
    /// Stop and exit.
    End,
    /// Start/stop loopback capture of the console session's speakers (M8).
    Audio(bool),
    /// A chat message from the controller (unattended sessions).
    Chat(String),
    /// Start clipboard sync in the user's session (`max_bytes` per item).
    ClipStart {
        max_bytes: u64,
    },
    ClipStop,
    /// The controller's clipboard changed: offer it (delayed rendering).
    ClipOffer {
        seq: u64,
        kinds: Vec<i32>,
    },
    /// Answer to [`FromHelper::ClipPaste`] (None = not available).
    ClipData {
        req: u64,
        data: Option<ClipData>,
    },
    /// The controller is typing in the chat.
    ChatTyping,
    /// The session can send the next picture: capture and encode one. The
    /// helper never works ahead, so nothing piles up behind a slow path.
    Want,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FromHelper {
    /// (codec, width, height, fps)
    Config(peer::VideoConfig),
    Screens(Vec<peer::Screen>),
    Video {
        key: bool,
        data: Vec<u8>,
    },
    Capture(peer::CaptureState),
    Cursor(peer::CursorPos),
    /// The local user pressed "Disconnect" on the indicator.
    Disconnect,
    Log(String),
    /// Speaker sound: 48 kHz stereo PCM, interleaved.
    Audio(Vec<i16>),
    /// Audio device state ("" = capturing).
    AudioNote(String),
    /// Chat text typed by the local user.
    Chat(String),
    /// The user's clipboard changed (read in the user's session).
    ClipLocal(ClipSnapshot),
    /// The user pastes remote content: fetch it (`kind`: `peer::ClipKind`).
    ClipPaste {
        req: u64,
        seq: u64,
        kind: i32,
    },
    /// The local user is typing in the chat popup.
    ChatTyping,
}

fn u64le(b: &[u8], at: usize) -> io::Result<u64> {
    b.get(at..at + 8)
        .map(|s| u64::from_le_bytes(s.try_into().expect("8 bytes")))
        .ok_or_else(|| bad("short message"))
}

/// `u32 len | bytes` chunk.
fn put(v: &mut Vec<u8>, b: &[u8]) {
    v.extend_from_slice(&(b.len() as u32).to_le_bytes());
    v.extend_from_slice(b);
}

fn take<'a>(b: &'a [u8], at: &mut usize) -> io::Result<&'a [u8]> {
    let n = u32le(b, *at)? as usize;
    let s = b
        .get(*at + 4..*at + 4 + n)
        .ok_or_else(|| bad("short chunk"))?;
    *at += 4 + n;
    Ok(s)
}

fn paths_bytes(p: &[std::path::PathBuf]) -> Vec<u8> {
    p.iter()
        .map(|x| x.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\0")
        .into_bytes()
}

fn paths_of(b: &[u8]) -> Vec<std::path::PathBuf> {
    String::from_utf8_lossy(b)
        .split('\0')
        .filter(|s| !s.is_empty())
        .take(1000)
        .map(std::path::PathBuf::from)
        .collect()
}

/// Snapshot: `flags(1: text, 2: image, 4: rtf, 8: html) | text | image | files | rtf | html`.
fn snap_bytes(s: &ClipSnapshot) -> Vec<u8> {
    let mut v = vec![
        u8::from(s.text.is_some())
            | (u8::from(s.image.is_some()) << 1)
            | (u8::from(s.rtf.is_some()) << 2)
            | (u8::from(s.html.is_some()) << 3),
    ];
    put(&mut v, s.text.as_deref().unwrap_or("").as_bytes());
    put(&mut v, s.image.as_deref().unwrap_or(&[]));
    put(&mut v, &paths_bytes(&s.files));
    put(&mut v, s.rtf.as_deref().unwrap_or(&[]));
    put(&mut v, s.html.as_deref().unwrap_or(&[]));
    v
}

fn snap_of(b: &[u8]) -> io::Result<ClipSnapshot> {
    let f = *b.first().ok_or_else(|| bad("empty clip"))?;
    let mut at = 1;
    let text = take(b, &mut at)?;
    let image = take(b, &mut at)?;
    let files = take(b, &mut at)?;
    let rtf = take(b, &mut at)?;
    let html = take(b, &mut at)?;
    Ok(ClipSnapshot {
        text: (f & 1 != 0).then(|| String::from_utf8_lossy(text).into_owned()),
        image: (f & 2 != 0).then(|| image.to_vec()),
        files: paths_of(files),
        rtf: (f & 4 != 0).then(|| rtf.to_vec()),
        html: (f & 8 != 0).then(|| html.to_vec()),
    })
}

fn u32le(b: &[u8], at: usize) -> io::Result<u32> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| bad("short message"))
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

fn pb<M: Message + Default>(b: &[u8]) -> io::Result<M> {
    M::decode(b).map_err(|e| bad(&e.to_string()))
}

impl ToHelper {
    pub fn encode(&self) -> (u8, Vec<u8>) {
        let n = |v: u32| v.to_le_bytes().to_vec();
        match self {
            ToHelper::Open(p) => {
                let mut b = vec![p.codec, p.encoder];
                for v in [p.fps, p.kbps, p.max_height] {
                    b.extend_from_slice(&v.to_le_bytes());
                }
                (1, b)
            }
            ToHelper::Bitrate(v) => (2, n(*v)),
            ToHelper::Fps(v) => (3, n(*v)),
            ToHelper::Key => (4, vec![]),
            ToHelper::Monitor(v) => (5, n(*v)),
            ToHelper::Scale(v) => (6, n(*v)),
            ToHelper::Mouse(m) => (7, m.encode_to_vec()),
            ToHelper::KeyEvent(k) => (8, k.encode_to_vec()),
            ToHelper::Special(k) => (9, k.to_le_bytes().to_vec()),
            ToHelper::ReleaseAll => (10, vec![]),
            ToHelper::Indicator {
                peer,
                notify,
                curtain,
            } => {
                let mut b = vec![u8::from(*notify), u8::from(*curtain)];
                b.extend_from_slice(peer.as_bytes());
                (11, b)
            }
            ToHelper::End => (12, vec![]),
            ToHelper::Audio(on) => (13, vec![u8::from(*on)]),
            ToHelper::Chat(s) => (14, s.as_bytes().to_vec()),
            ToHelper::ClipStart { max_bytes } => (15, max_bytes.to_le_bytes().to_vec()),
            ToHelper::ClipStop => (16, vec![]),
            ToHelper::ClipOffer { seq, kinds } => {
                let mut b = seq.to_le_bytes().to_vec();
                for k in kinds {
                    b.extend_from_slice(&k.to_le_bytes());
                }
                (17, b)
            }
            ToHelper::ClipData { req, data } => {
                let mut b = req.to_le_bytes().to_vec();
                match data {
                    None => b.push(0),
                    Some(ClipData::Text(t)) => {
                        b.push(1);
                        b.extend_from_slice(t.as_bytes());
                    }
                    Some(ClipData::Image(i)) => {
                        b.push(2);
                        b.extend_from_slice(i);
                    }
                    Some(ClipData::Files(p)) => {
                        b.push(3);
                        b.extend_from_slice(&paths_bytes(p));
                    }
                    Some(ClipData::Rtf(d)) => {
                        b.push(4);
                        b.extend_from_slice(d);
                    }
                    Some(ClipData::Html(d)) => {
                        b.push(5);
                        b.extend_from_slice(d);
                    }
                }
                (18, b)
            }
            ToHelper::ChatTyping => (19, vec![]),
            ToHelper::Text(t) => (20, t.as_bytes().to_vec()),
            ToHelper::Want => (21, vec![]),
        }
    }

    pub fn decode(ty: u8, b: &[u8]) -> io::Result<ToHelper> {
        Ok(match ty {
            1 => {
                if b.len() != 14 {
                    return Err(bad("Open: bad length"));
                }
                ToHelper::Open(OpenParams {
                    codec: b[0],
                    encoder: b[1],
                    fps: u32le(b, 2)?,
                    kbps: u32le(b, 6)?,
                    max_height: u32le(b, 10)?,
                })
            }
            2 => ToHelper::Bitrate(u32le(b, 0)?),
            3 => ToHelper::Fps(u32le(b, 0)?),
            4 => ToHelper::Key,
            5 => ToHelper::Monitor(u32le(b, 0)?),
            6 => ToHelper::Scale(u32le(b, 0)?),
            7 => ToHelper::Mouse(pb(b)?),
            8 => ToHelper::KeyEvent(pb(b)?),
            9 => ToHelper::Special(u32le(b, 0)? as i32),
            10 => ToHelper::ReleaseAll,
            11 if b.len() >= 2 => ToHelper::Indicator {
                notify: b[0] != 0,
                curtain: b[1] != 0,
                peer: String::from_utf8_lossy(&b[2..]).into_owned(),
            },
            12 => ToHelper::End,
            13 if b.len() == 1 => ToHelper::Audio(b[0] != 0),
            14 => {
                ToHelper::Chat(String::from_utf8_lossy(&b[..b.len().min(16 * 1024)]).into_owned())
            }
            15 => ToHelper::ClipStart {
                max_bytes: u64le(b, 0)?,
            },
            16 => ToHelper::ClipStop,
            17 if b.len() >= 8 && (b.len() - 8).is_multiple_of(4) => ToHelper::ClipOffer {
                seq: u64le(b, 0)?,
                kinds: b[8..]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .take(8)
                    .map(|c| i32::from_le_bytes(*c))
                    .collect(),
            },
            18 if b.len() >= 9 => {
                let p = &b[9..];
                ToHelper::ClipData {
                    req: u64le(b, 0)?,
                    data: match b[8] {
                        1 => Some(ClipData::Text(String::from_utf8_lossy(p).into_owned())),
                        2 => Some(ClipData::Image(p.to_vec())),
                        3 => Some(ClipData::Files(paths_of(p))),
                        4 => Some(ClipData::Rtf(p.to_vec())),
                        5 => Some(ClipData::Html(p.to_vec())),
                        _ => None,
                    },
                }
            }
            19 => ToHelper::ChatTyping,
            20 => {
                ToHelper::Text(String::from_utf8_lossy(&b[..b.len().min(16 * 1024)]).into_owned())
            }
            21 => ToHelper::Want,
            _ => return Err(bad("unknown message to helper")),
        })
    }
}

impl FromHelper {
    pub fn encode(&self) -> (u8, Vec<u8>) {
        match self {
            FromHelper::Config(c) => (1, c.encode_to_vec()),
            FromHelper::Screens(v) => {
                let mut b = Vec::new();
                for s in v {
                    // Length-delimited encoding cannot fail into a Vec.
                    let _ = s.encode_length_delimited(&mut b);
                }
                (2, b)
            }
            FromHelper::Video { key, data } => {
                let mut b = Vec::with_capacity(data.len() + 1);
                b.push(u8::from(*key));
                b.extend_from_slice(data);
                (3, b)
            }
            FromHelper::Capture(c) => (4, c.encode_to_vec()),
            FromHelper::Cursor(c) => (5, c.encode_to_vec()),
            FromHelper::Disconnect => (6, vec![]),
            FromHelper::Log(s) => (7, s.as_bytes().to_vec()),
            FromHelper::Audio(pcm) => (8, pcm.iter().flat_map(|s| s.to_le_bytes()).collect()),
            FromHelper::AudioNote(s) => (9, s.as_bytes().to_vec()),
            FromHelper::Chat(s) => (10, s.as_bytes().to_vec()),
            FromHelper::ClipLocal(s) => (11, snap_bytes(s)),
            FromHelper::ClipPaste { req, seq, kind } => {
                let mut b = req.to_le_bytes().to_vec();
                b.extend_from_slice(&seq.to_le_bytes());
                b.extend_from_slice(&kind.to_le_bytes());
                (12, b)
            }
            FromHelper::ChatTyping => (13, vec![]),
        }
    }

    pub fn decode(ty: u8, b: &[u8]) -> io::Result<FromHelper> {
        Ok(match ty {
            1 => FromHelper::Config(pb(b)?),
            2 => {
                let mut v = Vec::new();
                let mut rest = b;
                while !rest.is_empty() {
                    v.push(
                        peer::Screen::decode_length_delimited(&mut rest)
                            .map_err(|e| bad(&e.to_string()))?,
                    );
                    if v.len() > 64 {
                        return Err(bad("too many screens"));
                    }
                }
                FromHelper::Screens(v)
            }
            3 if !b.is_empty() => FromHelper::Video {
                key: b[0] != 0,
                data: b[1..].to_vec(),
            },
            4 => FromHelper::Capture(pb(b)?),
            5 => FromHelper::Cursor(pb(b)?),
            6 => FromHelper::Disconnect,
            7 => FromHelper::Log(String::from_utf8_lossy(&b[..b.len().min(4096)]).into_owned()),
            8 if b.len().is_multiple_of(4) => FromHelper::Audio(
                b.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|s| i16::from_le_bytes(*s))
                    .collect(),
            ),
            9 => {
                FromHelper::AudioNote(String::from_utf8_lossy(&b[..b.len().min(512)]).into_owned())
            }
            10 => {
                FromHelper::Chat(String::from_utf8_lossy(&b[..b.len().min(16 * 1024)]).into_owned())
            }
            11 => FromHelper::ClipLocal(snap_of(b)?),
            12 if b.len() == 20 => FromHelper::ClipPaste {
                req: u64le(b, 0)?,
                seq: u64le(b, 8)?,
                kind: u32le(b, 16)? as i32,
            },
            13 => FromHelper::ChatTyping,
            _ => return Err(bad("unknown message from helper")),
        })
    }
}

pub fn write_msg(w: &mut impl Write, ty: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() + 1 > MAX_MSG {
        return Err(bad("message too large"));
    }
    let mut head = [0u8; 5];
    head[..4].copy_from_slice(&((payload.len() + 1) as u32).to_le_bytes());
    head[4] = ty;
    w.write_all(&head)?;
    w.write_all(payload)?;
    w.flush()
}

/// Reads one message; `Ok(None)` on a clean end of stream.
pub fn read_msg(r: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) if e.raw_os_error() == Some(109) => return Ok(None), // ERROR_BROKEN_PIPE
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > MAX_MSG {
        return Err(bad("bad message length"));
    }
    let mut ty = [0u8; 1];
    r.read_exact(&mut ty)?;
    let mut b = vec![0u8; len - 1];
    r.read_exact(&mut b)?;
    Ok(Some((ty[0], b)))
}

pub fn send_to_helper(w: &mut impl Write, m: &ToHelper) -> io::Result<()> {
    let (t, b) = m.encode();
    write_msg(w, t, &b)
}

pub fn send_from_helper(w: &mut impl Write, m: &FromHelper) -> io::Result<()> {
    let (t, b) = m.encode();
    write_msg(w, t, &b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let to = [
            ToHelper::Open(OpenParams {
                codec: 1,
                encoder: 2,
                fps: 30,
                kbps: 4000,
                max_height: 720,
            }),
            ToHelper::Bitrate(1500),
            ToHelper::Fps(15),
            ToHelper::Key,
            ToHelper::Monitor(1),
            ToHelper::Scale(50),
            ToHelper::Mouse(peer::MouseEvent {
                x: 100,
                y: 65535,
                buttons: 1,
                wheel: -120,
                ..Default::default()
            }),
            ToHelper::KeyEvent(peer::KeyEvent {
                scancode: 0x1d,
                flags: 3,
            }),
            ToHelper::Special(1),
            ToHelper::ReleaseAll,
            ToHelper::Indicator {
                peer: "123 456 782".into(),
                notify: true,
                curtain: false,
            },
            ToHelper::End,
            ToHelper::Chat("hi 👋".into()),
            ToHelper::ClipStart {
                max_bytes: 32 << 20,
            },
            ToHelper::ClipStop,
            ToHelper::ClipOffer {
                seq: 7,
                kinds: vec![0, 1, 2],
            },
            ToHelper::ClipData {
                req: 3,
                data: Some(ClipData::Text("текст".into())),
            },
            ToHelper::ClipData {
                req: 4,
                data: Some(ClipData::Image(vec![1, 2, 3])),
            },
            ToHelper::ClipData {
                req: 5,
                data: Some(ClipData::Files(vec!["C:\\a.txt".into(), "D:\\б".into()])),
            },
            ToHelper::ClipData { req: 6, data: None },
            ToHelper::ClipData {
                req: 7,
                data: Some(ClipData::Rtf(b"{\\rtf1 x}".to_vec())),
            },
            ToHelper::ClipData {
                req: 8,
                data: Some(ClipData::Html(b"Version:0.9".to_vec())),
            },
            ToHelper::ChatTyping,
            ToHelper::Audio(true),
            ToHelper::Audio(false),
        ];
        let mut buf = Vec::new();
        for m in &to {
            send_to_helper(&mut buf, m).unwrap();
        }
        let mut r = buf.as_slice();
        for m in &to {
            let (t, b) = read_msg(&mut r).unwrap().unwrap();
            assert_eq!(&ToHelper::decode(t, &b).unwrap(), m);
        }
        assert!(read_msg(&mut r).unwrap().is_none(), "clean EOF");

        let from = [
            FromHelper::Config(peer::VideoConfig {
                codec: 0,
                width: 1920,
                height: 1080,
                fps: 30,
            }),
            FromHelper::Screens(vec![
                peer::Screen {
                    index: 0,
                    width: 1920,
                    height: 1080,
                    primary: true,
                    name: "A".into(),
                    ..Default::default()
                },
                peer::Screen {
                    index: 1,
                    x: -1280,
                    width: 1280,
                    height: 1024,
                    ..Default::default()
                },
            ]),
            FromHelper::Screens(vec![]),
            FromHelper::Video {
                key: true,
                data: vec![0, 0, 0, 1, 0x65, 9],
            },
            FromHelper::Capture(peer::CaptureState {
                state: 3,
                message: "secure".into(),
                backend: "dxgi".into(),
            }),
            FromHelper::Cursor(peer::CursorPos {
                x: 5,
                y: 6,
                visible: true,
                shape_id: 32512,
            }),
            FromHelper::Disconnect,
            FromHelper::Audio(vec![0, -32768, 32767, 5]),
            FromHelper::AudioNote("no audio device".into()),
            FromHelper::Log("hello".into()),
            FromHelper::Chat("привет".into()),
            FromHelper::ClipLocal(ClipSnapshot {
                text: Some("hi".into()),
                image: Some(vec![9; 40]),
                files: vec!["C:\\x".into()],
                rtf: Some(b"{\\rtf1 r}".to_vec()),
                html: Some(vec![]),
            }),
            FromHelper::ClipLocal(ClipSnapshot {
                text: Some(String::new()),
                image: None,
                files: vec![],
                ..Default::default()
            }),
            FromHelper::ClipPaste {
                req: 1,
                seq: 2,
                kind: 1,
            },
            FromHelper::ChatTyping,
        ];
        let mut buf = Vec::new();
        for m in &from {
            send_from_helper(&mut buf, m).unwrap();
        }
        let mut r = buf.as_slice();
        for m in &from {
            let (t, b) = read_msg(&mut r).unwrap().unwrap();
            assert_eq!(&FromHelper::decode(t, &b).unwrap(), m);
        }
    }

    #[test]
    fn rejects_garbage() {
        assert!(ToHelper::decode(99, &[]).is_err());
        assert!(ToHelper::decode(1, &[0; 3]).is_err());
        assert!(ToHelper::decode(2, &[1]).is_err());
        assert!(FromHelper::decode(3, &[]).is_err());
        assert!(FromHelper::decode(1, &[0xff, 0xff]).is_err());
        // Length 0 / over the limit / truncated body.
        assert!(read_msg(&mut [0u8, 0, 0, 0].as_slice()).is_err());
        assert!(read_msg(&mut [0xffu8, 0xff, 0xff, 0x7f].as_slice()).is_err());
        assert!(read_msg(&mut [5u8, 0, 0, 0, 1].as_slice()).is_err());
        // Fuzz-ish: random bytes never panic.
        let mut seed = 0x1234_5678u32;
        for _ in 0..2000 {
            let mut b = vec![0u8; (seed % 64) as usize];
            for x in &mut b {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                *x = seed as u8;
            }
            let ty = b.first().copied().unwrap_or(0) % 14;
            let _ = ToHelper::decode(ty, &b);
            let _ = FromHelper::decode(ty, &b);
            let _ = read_msg(&mut b.as_slice());
        }
    }

    /// `TextInput` (cap `input.text.v1`) to the helper (service sessions): any script and
    /// emoji survive the pipe frame.
    #[test]
    fn text_input_round_trips() {
        let to = [
            ToHelper::Text("Привет, 世界 👋\r\n".into()),
            ToHelper::Text(String::new()),
        ];
        let mut buf = Vec::new();
        for m in &to {
            send_to_helper(&mut buf, m).unwrap();
        }
        let mut r = buf.as_slice();
        for m in &to {
            let (t, b) = read_msg(&mut r).unwrap().unwrap();
            assert_eq!(t, 20);
            assert_eq!(&ToHelper::decode(t, &b).unwrap(), m);
        }
    }

    /// The request for the next picture, and short messages around it.
    #[test]
    fn want_round_trip() {
        let mut pipe = Vec::new();
        send_to_helper(&mut pipe, &ToHelper::Want).unwrap();
        send_to_helper(&mut pipe, &ToHelper::Fps(30)).unwrap();
        let mut r = pipe.as_slice();
        for want in [ToHelper::Want, ToHelper::Fps(30)] {
            let (t, b) = read_msg(&mut r).unwrap().unwrap();
            assert_eq!(ToHelper::decode(t, &b).unwrap(), want);
        }
        assert!(read_msg(&mut r).unwrap().is_none());
    }
}
