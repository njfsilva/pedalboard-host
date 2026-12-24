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

/// Real-time clock and active-sensing bytes are ignored by the event log and mappings (the
/// midir callback ignores them too); 0xF8 and above are clock/system real-time.
fn loggable(bytes: &[u8]) -> bool {
    bytes.first().is_some_and(|b| *b < 0xF8)
}

#[derive(Default)]
pub struct Inputs {
    // Held only so the connections stay open until `Inputs` is dropped.
    #[allow(dead_code)]
    conns: Vec<MidiInputConnection<()>>,
}

impl Inputs {
    // The OS MIDI port enumeration and connection calls are concrete `midir` types and need
    // real hardware to exercise, so unit tests cannot cover this boundary.
    #[mutants::skip]
    pub fn open(enabled: &[String], to_audio: Arc<Mutex<rtrb::Producer<MidiEvent>>>, to_ui: Sender<Incoming>, ctx: egui::Context) -> (Inputs, Vec<String>) {
        let (mut conns, mut errors) = (Vec::new(), Vec::new());
        for name in port_names() {
            if !port_enabled(enabled, &name) {
                continue;
            }
            let mut mi = match MidiInput::new(CLIENT) {
                Ok(m) => m,
                Err(e) => {
                    errors.push(format!("MIDI: {e}"));
                    break;
                }
            };
            mi.ignore(Ignore::TimeAndActiveSense);
            let Some(port) = mi.ports().into_iter().find(|p| mi.port_name(p).ok().as_deref() == Some(name.as_str())) else { continue };
            let (a, u, c) = (to_audio.clone(), to_ui.clone(), ctx.clone());
            let cb = move |_t: u64, bytes: &[u8], _: &mut ()| {
                if let Some(ev) = MidiEvent::new(bytes) {
                    if let Ok(mut p) = a.lock() {
                        let _ = p.push(ev);
                    }
                }
                if loggable(bytes) {
                    let _ = u.send(Incoming::Midi(bytes.to_vec(), std::time::Instant::now()));
                    c.request_repaint();
                    crate::tray::wake();
                }
            };
            match mi.connect(&port, "input", cb, ()) {
                Ok(conn) => conns.push(conn),
                Err(e) => errors.push(format!("MIDI: could not open {name}: {e}")),
            }
        }
        (Inputs { conns }, errors)
    }
}

// Enumerates real OS MIDI ports through `midir`, which cannot be unit-tested without hardware.
#[mutants::skip]
pub fn port_names() -> Vec<String> {
    let Ok(mi) = MidiInput::new(CLIENT) else { return Vec::new() };
    mi.ports().iter().filter_map(|p| mi.port_name(p).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_port_list_means_all_and_a_list_limits_to_its_names() {
        assert!(port_enabled(&[], "MOTU M Series"));
        assert!(port_enabled(&["MOTU M Series".to_string()], "MOTU M Series"));
        assert!(!port_enabled(&["Other".to_string()], "MOTU M Series"));
        // The off sentinel is just an ordinary non-matching name, never a wildcard.
        assert_eq!(NONE, "<none>");
        assert!(!port_enabled(&[NONE.to_string()], "MOTU M Series"));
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
}
