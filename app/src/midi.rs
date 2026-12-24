//! MIDI inputs. Each port's callback runs on the driver's own thread: it hands the event
//! straight to the audio thread (mappings act there without waiting for the screen), then tells
//! the window (event log, patch changes, application mappings).

use crate::app::Incoming;
use crate::engine::MidiEvent;
use midir::{Ignore, MidiInput, MidiInputConnection};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

/// Stored in the settings when every port is switched off (an empty list means all ports).
pub const NONE: &str = "<none>";
const CLIENT: &str = "Pedalboard Host";

fn port_enabled(enabled: &[String], name: &str) -> bool {
    enabled.is_empty() || enabled.contains(&name.to_string())
}

fn selected_ports(enabled: &[String], names: Vec<String>) -> Vec<String> {
    names.into_iter().filter(|name| port_enabled(enabled, name)).collect()
}

/// Real-time clock and active-sensing bytes are ignored by the event log and mappings (the
/// midir callback ignores them too); 0xF8 and above are clock/system real-time.
fn loggable(bytes: &[u8]) -> bool {
    bytes.first().is_some_and(|b| *b < 0xF8)
}

/// Outcome of opening one of the selected ports on a MIDI backend.
enum PortOpen<C> {
    Opened(C),
    Missing,
    Error(String),
    Fatal(String),
}

trait MidiBackend {
    type Connection;
    fn open_port<F>(&mut self, name: &str, cb: F) -> PortOpen<Self::Connection>
    where
        F: FnMut(u64, &[u8], &mut ()) + Send + 'static;
}

fn deliver(bytes: &[u8], to_audio: &Arc<Mutex<rtrb::Producer<MidiEvent>>>, to_ui: &Sender<Incoming>, ctx: &egui::Context) {
    if let Some(ev) = MidiEvent::new(bytes) {
        if let Ok(mut p) = to_audio.lock() {
            let _ = p.push(ev);
        }
    }
    if loggable(bytes) {
        let _ = to_ui.send(Incoming::Midi(bytes.to_vec(), std::time::Instant::now()));
        ctx.request_repaint();
        crate::tray::wake();
    }
}

fn open_ports<B: MidiBackend>(
    backend: &mut B,
    enabled: &[String],
    names: Vec<String>,
    to_audio: Arc<Mutex<rtrb::Producer<MidiEvent>>>,
    to_ui: Sender<Incoming>,
    ctx: egui::Context,
) -> (Vec<B::Connection>, Vec<String>) {
    let (mut conns, mut errors) = (Vec::new(), Vec::new());
    for name in selected_ports(enabled, names) {
        let (a, u, c) = (to_audio.clone(), to_ui.clone(), ctx.clone());
        let cb = move |_t: u64, bytes: &[u8], _: &mut ()| deliver(bytes, &a, &u, &c);
        match backend.open_port(&name, cb) {
            PortOpen::Opened(conn) => conns.push(conn),
            PortOpen::Missing => {}
            PortOpen::Error(e) => errors.push(e),
            PortOpen::Fatal(e) => {
                errors.push(e);
                break;
            }
        }
    }
    (conns, errors)
}

struct MidirBackend;

impl MidiBackend for MidirBackend {
    type Connection = MidiInputConnection<()>;

    // OS boundary: delegates to the midir-backed port opener.
    #[mutants::skip]
    fn open_port<F>(&mut self, name: &str, cb: F) -> PortOpen<Self::Connection>
    where
        F: FnMut(u64, &[u8], &mut ()) + Send + 'static,
    {
        real_open_port(name, cb)
    }
}

// OS boundary: midir creates a client, enumerates ports and connects real MIDI hardware.
#[mutants::skip]
fn real_open_port<F>(name: &str, cb: F) -> PortOpen<MidiInputConnection<()>>
where
    F: FnMut(u64, &[u8], &mut ()) + Send + 'static,
{
    let mut mi = match MidiInput::new(CLIENT) {
        Ok(m) => m,
        Err(e) => return PortOpen::Fatal(format!("MIDI: {e}")),
    };
    mi.ignore(Ignore::TimeAndActiveSense);
    let Some(port) = mi.ports().into_iter().find(|p| mi.port_name(p).ok().as_deref() == Some(name)) else {
        return PortOpen::Missing;
    };
    match mi.connect(&port, "input", cb, ()) {
        Ok(conn) => PortOpen::Opened(conn),
        Err(e) => PortOpen::Error(format!("MIDI: could not open {name}: {e}")),
    }
}

#[derive(Default)]
pub struct Inputs {
    // Held only so the connections stay open until `Inputs` is dropped.
    #[allow(dead_code)]
    conns: Vec<MidiInputConnection<()>>,
}

impl Inputs {
    // OS boundary: opens real MIDI hardware through midir. Port selection, callback delivery and
    // error handling are tested through `open_ports` with a fake backend.
    #[mutants::skip]
    pub fn open(enabled: &[String], to_audio: Arc<Mutex<rtrb::Producer<MidiEvent>>>, to_ui: Sender<Incoming>, ctx: egui::Context) -> (Inputs, Vec<String>) {
        let (conns, errors) = open_ports(&mut MidirBackend, enabled, port_names(), to_audio, to_ui, ctx);
        (Inputs { conns }, errors)
    }
}

// OS boundary: enumerates real OS MIDI ports through midir, which needs a MIDI driver.
#[mutants::skip]
pub fn port_names() -> Vec<String> {
    let Ok(mi) = MidiInput::new(CLIENT) else { return Vec::new() };
    mi.ports().iter().filter_map(|p| mi.port_name(p).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn midi_ring() -> (Arc<Mutex<rtrb::Producer<MidiEvent>>>, rtrb::Consumer<MidiEvent>) {
        let (tx, rx) = rtrb::RingBuffer::new(8);
        (Arc::new(Mutex::new(tx)), rx)
    }

    enum FakeOutcome {
        Open,
        Missing,
        Fail(&'static str),
        Fatal(&'static str),
    }

    struct FakeConnection {
        name: String,
        cb: Box<dyn FnMut(u64, &[u8], &mut ()) + Send>,
    }

    struct FakeBackend {
        outcomes: std::collections::VecDeque<FakeOutcome>,
        seen: Vec<String>,
    }

    impl MidiBackend for FakeBackend {
        type Connection = FakeConnection;

        fn open_port<F>(&mut self, name: &str, cb: F) -> PortOpen<FakeConnection>
        where
            F: FnMut(u64, &[u8], &mut ()) + Send + 'static,
        {
            self.seen.push(name.to_string());
            match self.outcomes.pop_front().unwrap_or(FakeOutcome::Missing) {
                FakeOutcome::Open => PortOpen::Opened(FakeConnection { name: name.to_string(), cb: Box::new(cb) }),
                FakeOutcome::Missing => PortOpen::Missing,
                FakeOutcome::Fail(e) => PortOpen::Error(e.to_string()),
                FakeOutcome::Fatal(e) => PortOpen::Fatal(e.to_string()),
            }
        }
    }

    #[test]
    fn an_empty_port_list_means_all_and_a_list_limits_to_its_names() {
        assert!(port_enabled(&[], "MOTU M Series"));
        assert!(port_enabled(&["MOTU M Series".to_string()], "MOTU M Series"));
        assert!(!port_enabled(&["Other".to_string()], "MOTU M Series"));
        // The off sentinel is just an ordinary non-matching name, never a wildcard.
        assert_eq!(NONE, "<none>");
        assert!(!port_enabled(&[NONE.to_string()], "MOTU M Series"));

        let names = vec!["A".to_string(), "B".to_string(), "C".to_string()];
        assert_eq!(selected_ports(&[], names.clone()), names);
        assert_eq!(selected_ports(&["B".to_string()], names.clone()), vec!["B".to_string()]);
        assert!(selected_ports(&[NONE.to_string()], names).is_empty());
    }

    #[test]
    fn real_time_bytes_stay_out_of_the_event_log() {
        assert!(loggable(&[0x90, 60, 100]));
        assert!(loggable(&[0xF7]));
        assert!(!loggable(&[0xF8]));
        assert!(!loggable(&[0xFE]));
        assert!(!loggable(&[0xFF]));
        assert!(!loggable(&[]));
    }

    #[test]
    fn incoming_bytes_go_to_audio_when_valid_and_to_the_log_when_loggable() {
        let (audio, mut audio_rx) = midi_ring();
        let (ui, ui_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();

        deliver(&[0x90, 60, 100], &audio, &ui, &ctx);
        assert_eq!(audio_rx.pop().unwrap(), MidiEvent::new(&[0x90, 60, 100]).unwrap());
        assert!(matches!(ui_rx.try_recv(), Ok(Incoming::Midi(b, _)) if b == vec![0x90, 60, 100]));

        // Real-time clock bytes still reach the audio thread but not the event log.
        deliver(&[0xF8], &audio, &ui, &ctx);
        assert_eq!(audio_rx.pop().unwrap(), MidiEvent::new(&[0xF8]).unwrap());
        assert!(ui_rx.try_recv().is_err());

        // A non-status byte is logged but is not a playable MIDI event.
        deliver(&[0x40], &audio, &ui, &ctx);
        assert!(audio_rx.pop().is_err());
        assert!(matches!(ui_rx.try_recv(), Ok(Incoming::Midi(b, _)) if b == vec![0x40]));

        // Empty chunks do nothing at all.
        deliver(&[], &audio, &ui, &ctx);
        assert!(audio_rx.pop().is_err());
        assert!(ui_rx.try_recv().is_err());
    }

    #[test]
    fn open_ports_connects_matching_ports_and_collects_errors_without_stopping() {
        let (audio, mut audio_rx) = midi_ring();
        let (ui, ui_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let mut backend = FakeBackend {
            outcomes: [FakeOutcome::Open, FakeOutcome::Missing, FakeOutcome::Fail("connect failed"), FakeOutcome::Open].into(),
            seen: Vec::new(),
        };
        let names = ["A", "B", "C", "D"].into_iter().map(String::from).collect();
        let (mut conns, errors) = open_ports(&mut backend, &[], names, audio.clone(), ui.clone(), ctx.clone());

        assert_eq!(backend.seen, ["A", "B", "C", "D"]);
        assert_eq!(errors, ["connect failed"]);
        assert_eq!(conns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["A", "D"]);

        // The callback built for a connection feeds both the audio ring and the event log.
        (conns[0].cb)(0, &[0x91, 62, 110], &mut ());
        assert_eq!(audio_rx.pop().unwrap(), MidiEvent::new(&[0x91, 62, 110]).unwrap());
        assert!(matches!(ui_rx.try_recv(), Ok(Incoming::Midi(b, _)) if b == vec![0x91, 62, 110]));
    }

    #[test]
    fn a_fatal_backend_error_is_reported_and_stops_opening_further_ports() {
        let (audio, _audio_rx) = midi_ring();
        let (ui, _ui_rx) = std::sync::mpsc::channel();
        let mut backend = FakeBackend {
            outcomes: [FakeOutcome::Fatal("cannot initialise"), FakeOutcome::Open].into(),
            seen: Vec::new(),
        };
        let (conns, errors) = open_ports(&mut backend, &[], vec!["A".to_string(), "B".to_string()], audio, ui, egui::Context::default());
        assert!(conns.is_empty());
        assert_eq!(errors, ["cannot initialise"]);
        assert_eq!(backend.seen, ["A"]);
    }
}
