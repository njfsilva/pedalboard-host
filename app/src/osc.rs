//! OSC over UDP. A small thread decodes messages and bundles, hands the first number of each
//! message to the audio thread (OSC mappings act there) and passes the whole message to the
//! window for the event log and application mappings.

use crate::app::Incoming;
use crate::engine::{osc_hash, OscEvent};
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub enum Arg {
    F(f32),
    I(i32),
    D(f64),
    H(i64),
    S(String),
    B(Vec<u8>),
    True,
    False,
    Nil,
    Impulse,
    /// OSC MIDI: port, status, data1, data2.
    Midi([u8; 4]),
}

impl Arg {
    pub fn value(&self) -> Option<f32> {
        match self {
            Arg::F(v) => Some(*v),
            Arg::I(v) => Some(*v as f32),
            Arg::D(v) => Some(*v as f32),
            Arg::H(v) => Some(*v as f32),
            Arg::True | Arg::Impulse => Some(1.0),
            Arg::False => Some(0.0),
            _ => None,
        }
    }
}

pub struct Message {
    pub address: String,
    pub tags: String,
    pub args: Vec<Arg>,
}

pub struct Server {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// Why the multicast group couldn't be joined; the server still listens on the port.
    pub warning: Option<String>,
}

impl Server {
    /// Listens on every interface at `port`, as the original binds its socket (0x140016fa0), and
    /// with a multicast address also joins that group on any interface, so messages sent to the
    /// group arrive as well as ones sent straight to this computer.
    pub fn start(port: u16, multicast: Option<Ipv4Addr>, to_audio: Arc<Mutex<rtrb::Producer<OscEvent>>>, to_ui: Sender<Incoming>, ctx: egui::Context) -> Result<Server, String> {
        let sock = UdpSocket::bind(("0.0.0.0", port)).map_err(|e| e.to_string())?;
        sock.set_read_timeout(Some(Duration::from_millis(200))).map_err(|e| e.to_string())?;
        let warning = multicast.and_then(|g| sock.join_multicast_v4(&g, &Ipv4Addr::UNSPECIFIED).err().map(|e| format!("could not join multicast group {g}: {e}")));
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name("osc".into())
            .spawn(move || {
                let mut buf = vec![0u8; 65536];
                while !s.load(Ordering::Relaxed) {
                    let Ok(n) = sock.recv(&mut buf) else { continue };
                    let mut msgs = Vec::new();
                    parse_packet(&buf[..n], &mut msgs, 0);
                    for m in msgs {
                        if let Ok(mut p) = to_audio.lock() {
                            let hash = osc_hash(&m.address);
                            let mut index = 0u16;
                            for a in &m.args {
                                if let Arg::F(v) = a {
                                    let _ = p.push(OscEvent::float(hash, index, *v));
                                    index = index.saturating_add(1);
                                }
                            }
                            if let Some(bytes) = midi_bytes(&m) {
                                let _ = p.push(OscEvent::midi(hash, bytes));
                            }
                        }
                        let _ = to_ui.send(Incoming::Osc { address: m.address, tags: m.tags, args: m.args, received: std::time::Instant::now() });
                    }
                    ctx.request_repaint();
                    crate::tray::wake();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Server { stop, thread: Some(thread), warning })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn read_str(b: &[u8], pos: &mut usize) -> Option<String> {
    let start = *pos;
    let len = b.get(start..)?.iter().position(|&c| c == 0)?;
    let s = String::from_utf8_lossy(&b[start..start + len]).into_owned();
    *pos = (start + len + 4) & !3;
    Some(s)
}

fn read4(b: &[u8], pos: &mut usize) -> Option<[u8; 4]> {
    let v = b.get(*pos..*pos + 4)?.try_into().ok()?;
    *pos += 4;
    Some(v)
}

fn read8(b: &[u8], pos: &mut usize) -> Option<[u8; 8]> {
    let v = b.get(*pos..*pos + 8)?.try_into().ok()?;
    *pos += 8;
    Some(v)
}

/// Decodes a packet: a message, or a bundle of messages and bundles.
pub fn parse_packet(b: &[u8], out: &mut Vec<Message>, depth: u32) {
    if depth > 8 || b.is_empty() {
        return;
    }
    if b.starts_with(b"#bundle\0") {
        let mut pos = 16;
        while let Some(rest) = b.get(pos..) {
            let Some(h) = rest.get(..4) else { break };
            let size = i32::from_be_bytes([h[0], h[1], h[2], h[3]]).max(0) as usize;
            pos += 4;
            let Some(inner) = b.get(pos..pos + size) else { break };
            parse_packet(inner, out, depth + 1);
            pos += size;
        }
        return;
    }
    if let Some(m) = parse_message(b) {
        out.push(m);
    }
}

fn parse_message(b: &[u8]) -> Option<Message> {
    let mut pos = 0;
    let address = read_str(b, &mut pos)?;
    if !address.starts_with('/') {
        return None;
    }
    let tags = if b.get(pos) == Some(&b',') { read_str(b, &mut pos)? } else { String::from(",") };
    let mut args = Vec::new();
    for t in tags.chars().skip(1) {
        let a = match t {
            'i' | 'c' | 'r' => Arg::I(i32::from_be_bytes(read4(b, &mut pos)?)),
            'm' => Arg::Midi(read4(b, &mut pos)?),
            'f' => Arg::F(f32::from_be_bytes(read4(b, &mut pos)?)),
            'h' | 't' => Arg::H(i64::from_be_bytes(read8(b, &mut pos)?)),
            'd' => Arg::D(f64::from_be_bytes(read8(b, &mut pos)?)),
            's' | 'S' => Arg::S(read_str(b, &mut pos)?),
            'b' => {
                let n = i32::from_be_bytes(read4(b, &mut pos)?).max(0) as usize;
                let data = b.get(pos..pos + n)?.to_vec();
                pos += (n + 3) & !3;
                Arg::B(data)
            }
            'T' => Arg::True,
            'F' => Arg::False,
            'N' => Arg::Nil,
            'I' => Arg::Impulse,
            '[' | ']' => continue,
            _ => break,
        };
        args.push(a);
    }
    Some(Message { address, tags: tags[1..].to_string(), args })
}

/// MIDI carried by an OSC message, as OscMappingManager::messageReceived builds it: a MIDI
/// argument's status and data bytes, else three ints, else three floats cast to ints.
pub fn midi_bytes(m: &Message) -> Option<[u8; 3]> {
    if let Some(Arg::Midi(b)) = m.args.iter().find(|a| matches!(a, Arg::Midi(_))) {
        return midi3(b[1], b[2], b[3]);
    }
    let ints: Vec<i32> = m.args.iter().filter_map(|a| if let Arg::I(v) = a { Some(*v) } else { None }).collect();
    if ints.len() > 2 {
        return midi3(ints[0] as u8, ints[1] as u8, ints[2] as u8);
    }
    let floats: Vec<f32> = m.args.iter().filter_map(|a| if let Arg::F(v) = a { Some(*v) } else { None }).collect();
    if floats.len() > 2 {
        return midi3(floats[0] as i32 as u8, floats[1] as i32 as u8, floats[2] as i32 as u8);
    }
    None
}

fn midi3(a: u8, b: u8, c: u8) -> Option<[u8; 3]> {
    (a >= 0x80).then_some([a, b, c])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_over_osc_prefers_a_midi_argument_then_three_ints_then_three_floats() {
        let midi = Message { address: "/n".into(), tags: "m".into(), args: vec![Arg::Midi([0, 0x90, 60, 100])] };
        assert_eq!(midi_bytes(&midi), Some([0x90, 60, 100]));
        let ints = Message { address: "/n".into(), tags: "iii".into(), args: vec![Arg::I(0x80), Arg::I(40), Arg::I(20)] };
        assert_eq!(midi_bytes(&ints), Some([0x80, 40, 20]));
        let floats = Message { address: "/n".into(), tags: "fff".into(), args: vec![Arg::F(144.0), Arg::F(60.9), Arg::F(100.2)] };
        assert_eq!(midi_bytes(&floats), Some([144, 60, 100]));
        let short = Message { address: "/n".into(), tags: "f".into(), args: vec![Arg::F(0.5)] };
        assert_eq!(midi_bytes(&short), None);
        // Exactly two ints or floats are not a MIDI message.
        let two_ints = Message { address: "/n".into(), tags: "ii".into(), args: vec![Arg::I(0x90), Arg::I(60)] };
        assert_eq!(midi_bytes(&two_ints), None);
        let two_floats = Message { address: "/n".into(), tags: "ff".into(), args: vec![Arg::F(144.0), Arg::F(60.0)] };
        assert_eq!(midi_bytes(&two_floats), None);
        // A status byte below 0x80 is not a MIDI status, whether an int or float.
        let bad = Message { address: "/n".into(), tags: "iii".into(), args: vec![Arg::I(60), Arg::I(100), Arg::I(0)] };
        assert_eq!(midi_bytes(&bad), None);
        let bad_floats = Message { address: "/n".into(), tags: "fff".into(), args: vec![Arg::F(60.0), Arg::F(100.0), Arg::F(0.0)] };
        assert_eq!(midi_bytes(&bad_floats), None);
        // A MIDI argument wins over ints and floats; ints win over floats regardless of order.
        let midi_and_ints = Message {
            address: "/n".into(),
            tags: "iiim".into(),
            args: vec![Arg::I(0x80), Arg::I(40), Arg::I(20), Arg::Midi([0, 0x91, 61, 101])],
        };
        assert_eq!(midi_bytes(&midi_and_ints), Some([0x91, 61, 101]));
        let mixed = Message {
            address: "/n".into(),
            tags: "fffiii".into(),
            args: vec![Arg::F(1.0), Arg::F(2.0), Arg::F(3.0), Arg::I(0x80), Arg::I(40), Arg::I(20)],
        };
        assert_eq!(midi_bytes(&mixed), Some([0x80, 40, 20]));
    }

    #[test]
    fn argument_values_cover_numbers_booleans_and_nothing_else() {
        assert_eq!(Arg::F(1.5).value(), Some(1.5));
        assert_eq!(Arg::I(-2).value(), Some(-2.0));
        assert_eq!(Arg::D(0.25).value(), Some(0.25));
        assert_eq!(Arg::H(3).value(), Some(3.0));
        assert_eq!(Arg::True.value(), Some(1.0));
        assert_eq!(Arg::Impulse.value(), Some(1.0));
        assert_eq!(Arg::False.value(), Some(0.0));
        assert_eq!(Arg::S("1".into()).value(), None);
        assert_eq!(Arg::B(vec![1]).value(), None);
        assert_eq!(Arg::Nil.value(), None);
        assert_eq!(Arg::Midi([0, 0x90, 60, 100]).value(), None);
    }

    fn osc_str(s: &str) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        while v.len() % 4 != 0 {
            v.push(0);
        }
        v
    }

    fn osc_msg(addr: &str, tags: &str, args: &[u8]) -> Vec<u8> {
        let mut v = osc_str(addr);
        if !tags.is_empty() {
            v.extend_from_slice(&osc_str(&format!(",{tags}")));
        }
        v.extend_from_slice(args);
        v
    }

    fn bundle(items: &[Vec<u8>]) -> Vec<u8> {
        let mut v = osc_str("#bundle");
        v.extend_from_slice(&[0u8; 8]);
        for it in items {
            v.extend_from_slice(&(it.len() as i32).to_be_bytes());
            v.extend_from_slice(it);
        }
        v
    }

    #[test]
    fn packets_decode_every_argument_type_and_default_tags() {
        let mut args = Vec::new();
        args.extend_from_slice(&42i32.to_be_bytes());
        args.extend_from_slice(&1.5f32.to_be_bytes());
        args.extend_from_slice(&osc_str("hi"));
        args.extend_from_slice(&3i32.to_be_bytes());
        args.extend_from_slice(&[1, 2, 3, 0]);
        args.extend_from_slice(&2.25f64.to_be_bytes());
        args.extend_from_slice(&(-5i64).to_be_bytes());
        args.extend_from_slice(&[0, 0x90, 60, 100]);
        let pkt = osc_msg("/mix", "ifsbTFNIdhm", &args);
        let mut out = Vec::new();
        parse_packet(&pkt, &mut out, 0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].address, "/mix");
        assert_eq!(out[0].tags, "ifsbTFNIdhm");
        assert_eq!(
            out[0].args,
            vec![
                Arg::I(42),
                Arg::F(1.5),
                Arg::S("hi".into()),
                Arg::B(vec![1, 2, 3]),
                Arg::True,
                Arg::False,
                Arg::Nil,
                Arg::Impulse,
                Arg::D(2.25),
                Arg::H(-5),
                Arg::Midi([0, 0x90, 60, 100]),
            ]
        );

        // Char and RGBA colour integers, 64-bit time tags and array brackets.
        let mut more = Vec::new();
        more.extend_from_slice(&0x41i32.to_be_bytes());
        more.extend_from_slice(&7i64.to_be_bytes());
        let pkt = osc_msg("/more", "[ct]", &more);
        let mut out = Vec::new();
        parse_packet(&pkt, &mut out, 0);
        assert_eq!(out[0].tags, "[ct]");
        assert_eq!(out[0].args, vec![Arg::I(0x41), Arg::H(7)]);

        // A message without a type tag string has no arguments.
        let mut out = Vec::new();
        parse_packet(&osc_msg("/ping", "", &[]), &mut out, 0);
        assert_eq!((out[0].address.as_str(), out[0].tags.as_str(), out[0].args.len()), ("/ping", "", 0));
    }

    #[test]
    fn bundles_recurse_and_bad_packets_are_skipped() {
        let m1 = osc_msg("/a", "i", &1i32.to_be_bytes());
        let m2 = osc_msg("/b", "f", &0.5f32.to_be_bytes());
        let inner = bundle(&[m1, m2]);
        let outer = bundle(&[inner, osc_msg("/c", "T", &[])]);
        let mut out = Vec::new();
        parse_packet(&outer, &mut out, 0);
        let addresses: Vec<&str> = out.iter().map(|m| m.address.as_str()).collect();
        assert_eq!(addresses, ["/a", "/b", "/c"]);

        // Non-addresses, truncated arguments and empty packets produce nothing.
        let mut out = Vec::new();
        parse_packet(&osc_msg("ping", "", &[]), &mut out, 0);
        parse_packet(&osc_msg("/x", "i", &[1, 2]), &mut out, 0);
        parse_packet(&osc_msg("/x", "s", b"abc"), &mut out, 0);
        parse_packet(&[], &mut out, 0);
        let bad_bundle = [osc_str("#bundle"), vec![0u8; 8], (-1i32).to_be_bytes().to_vec()].concat();
        parse_packet(&bad_bundle, &mut out, 0);
        assert!(out.is_empty());

        // Bundles nested more than 8 deep are ignored, while exactly 8 deep still decode.
        let mut eight = osc_msg("/edge", "i", &7i32.to_be_bytes());
        for _ in 0..8 {
            eight = bundle(&[eight]);
        }
        let mut out = Vec::new();
        parse_packet(&eight, &mut out, 0);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].address.as_str(), &out[0].args), ("/edge", &vec![Arg::I(7)]));
        let nine = bundle(&[eight]);
        let mut out = Vec::new();
        parse_packet(&nine, &mut out, 0);
        assert!(out.is_empty());

        let mut deep = osc_msg("/deep", "", &[]);
        for _ in 0..10 {
            deep = bundle(&[deep]);
        }
        let mut out = Vec::new();
        parse_packet(&deep, &mut out, 0);
        assert!(out.is_empty());
    }

    #[test]
    fn extended_tags_parse_and_unknown_tags_stop_argument_decoding() {
        let mut args = Vec::new();
        args.extend_from_slice(&0x72i32.to_be_bytes());
        args.extend_from_slice(&osc_str("Text"));
        args.extend_from_slice(&9i64.to_be_bytes());
        let pkt = osc_msg("/ext", "rSt", &args);
        let mut out = Vec::new();
        parse_packet(&pkt, &mut out, 0);
        assert_eq!(out[0].tags, "rSt");
        assert_eq!(out[0].args, vec![Arg::I(0x72), Arg::S("Text".into()), Arg::H(9)]);

        // An unknown tag stops decoding the remaining arguments but keeps what came before it.
        let pkt = osc_msg("/odd", "iqf", &[1, 2, 3, 4, 0, 0, 0, 0]);
        let mut out = Vec::new();
        parse_packet(&pkt, &mut out, 0);
        assert_eq!(out[0].tags, "iqf");
        assert_eq!(out[0].args, vec![Arg::I(0x0102_0304)]);
    }
}
