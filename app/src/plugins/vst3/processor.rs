//! The audio-thread half of a VST3 instance. Everything it touches per block is allocated up
//! front: bus tables, parameter queues, the note list and the transport context.

use super::com::*;
use super::host::{EventList, ParamChanges, Shared};
use super::{Instance, MIDI_CTRLS};
use crate::engine::{MidiEvent, ProcessArgs, Processor, MIDI_CAP};
use std::sync::Arc;

pub struct V3Proc {
    inst: Arc<Instance>,
    in_ch: Vec<i32>,
    out_ch: Vec<i32>,
    in_bufs: Vec<Vec<f32>>,
    out_bufs: Vec<Vec<f32>>,
    in_ptrs: Vec<*mut f32>,
    out_ptrs: Vec<*mut f32>,
    in_buses: Vec<AudioBusBuffers>,
    out_buses: Vec<AudioBusBuffers>,
    params_in: Box<ParamChanges>,
    params_out: Box<ParamChanges>,
    events: Box<EventList>,
    events_out: Box<EventList>,
    ctx: ProcessContext,
    shared: Arc<Shared>,
    to_ui: rtrb::Producer<(u32, f64)>,
    param_ids: Vec<u32>,
    midi_map: Vec<u32>,
    cap: usize,
    clock: i64,
}

// The pointer tables only ever point into buffers this struct owns or the graph lends per call.
unsafe impl Send for V3Proc {}

/// One `AudioBusBuffers` per bus, each pointing at its run of channel pointers.
fn bus_table(chans: &[i32], ptrs: &mut [*mut f32]) -> Vec<AudioBusBuffers> {
    let base = ptrs.as_mut_ptr();
    let mut at = 0;
    chans
        .iter()
        .map(|&n| {
            let b = AudioBusBuffers { num_channels: n, silence_flags: 0, buffers: unsafe { base.add(at) } };
            at += n as usize;
            b
        })
        .collect()
}

impl V3Proc {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        inst: Arc<Instance>,
        in_ch: Vec<i32>,
        out_ch: Vec<i32>,
        param_ids: Vec<u32>,
        midi_map: Vec<u32>,
        shared: Arc<Shared>,
        to_ui: rtrb::Producer<(u32, f64)>,
        block: usize,
    ) -> V3Proc {
        let queues = param_ids.len().clamp(16, 512);
        let mut p = V3Proc {
            inst,
            in_ch,
            out_ch,
            in_bufs: Vec::new(),
            out_bufs: Vec::new(),
            in_ptrs: Vec::new(),
            out_ptrs: Vec::new(),
            in_buses: Vec::new(),
            out_buses: Vec::new(),
            params_in: ParamChanges::new(queues),
            params_out: ParamChanges::new(queues),
            events: EventList::new(MIDI_CAP),
            events_out: EventList::new(MIDI_CAP),
            ctx: ProcessContext::default(),
            shared,
            to_ui,
            param_ids,
            midi_map,
            cap: 0,
            clock: 0,
        };
        p.alloc(block);
        p
    }

    fn alloc(&mut self, block: usize) {
        self.cap = block.max(16);
        let total = |ch: &[i32]| ch.iter().map(|&n| n as usize).sum::<usize>();
        self.in_bufs = vec![vec![0.0; self.cap]; total(&self.in_ch)];
        self.out_bufs = vec![vec![0.0; self.cap]; total(&self.out_ch)];
        self.in_ptrs = self.in_bufs.iter_mut().map(|b| b.as_mut_ptr()).collect();
        self.out_ptrs = self.out_bufs.iter_mut().map(|b| b.as_mut_ptr()).collect();
        self.in_buses = bus_table(&self.in_ch, &mut self.in_ptrs);
        self.out_buses = bus_table(&self.out_ch, &mut self.out_ptrs);
    }

}

/// Turns one MIDI event into a plugin event or, for controllers, a parameter change.
#[allow(clippy::too_many_arguments)]
fn midi_event(
    ev: &MidiEvent,
    frames: usize,
    events: &mut EventList,
    params_in: &mut ParamChanges,
    midi_map: &[u32],
    to_ui: &mut rtrb::Producer<(u32, f64)>,
) {
    let offset = (ev.frame as usize).min(frames - 1) as i32;
    let ch = (ev.data[0] & 0x0F) as i16;
    let (d1, d2) = (ev.data[1] & 0x7F, ev.data[2] & 0x7F);
    let mut e = Event { bus_index: 0, sample_offset: offset, ppq_position: 0.0, flags: EVENT_IS_LIVE, kind: 0, body: EventBody { raw: [0; 3] } };
    match ev.status() {
        0x90 if d2 > 0 => {
            e.kind = EVENT_NOTE_ON;
            e.body.note_on = NoteOn { channel: ch, pitch: d1 as i16, tuning: 0.0, velocity: d2 as f32 / 127.0, length: 0, note_id: -1 };
        }
        0x80 | 0x90 => {
            e.kind = EVENT_NOTE_OFF;
            e.body.note_off = NoteOff { channel: ch, pitch: d1 as i16, velocity: d2 as f32 / 127.0, note_id: -1, tuning: 0.0 };
        }
        0xA0 => {
            e.kind = EVENT_POLY_PRESSURE;
            e.body.poly = PolyPressure { channel: ch, pitch: d1 as i16, pressure: d2 as f32 / 127.0, note_id: -1 };
        }
        // Controllers reach VST3 plugins as parameters, through the plugin's own MIDI mapping.
        0xB0 => return midi_param(ch, d1 as usize, d2 as f64 / 127.0, offset, params_in, midi_map, to_ui),
        0xD0 => return midi_param(ch, CTRL_AFTERTOUCH, d1 as f64 / 127.0, offset, params_in, midi_map, to_ui),
        0xE0 => {
            let value = ((d2 as u32) << 7 | d1 as u32) as f64 / 16383.0;
            return midi_param(ch, CTRL_PITCH_BEND, value, offset, params_in, midi_map, to_ui);
        }
        _ => return,
    }
    events.push(e);
}

#[allow(clippy::too_many_arguments)]
fn midi_param(
    ch: i16,
    ctrl: usize,
    value: f64,
    offset: i32,
    params_in: &mut ParamChanges,
    midi_map: &[u32],
    to_ui: &mut rtrb::Producer<(u32, f64)>,
) {
    let id = midi_map[ch as usize * MIDI_CTRLS + ctrl];
    if id != u32::MAX {
        params_in.add(id, offset, value);
        let _ = to_ui.push((id, value));
    }
}

impl Processor for V3Proc {
    fn prepare(&mut self, sample_rate: f64, max_block: usize) {
        unsafe { self.inst.activate(sample_rate, max_block.max(16)) };
        self.alloc(max_block);
        self.clock = 0;
    }

    fn process(&mut self, a: &ProcessArgs) {
        let n = a.frames;
        if n == 0 || n > self.cap {
            for i in 0..a.outputs.len() {
                a.output(i).fill(0.0);
            }
            return;
        }
        // Private input copies (plugins may process in place); the first bus takes the graph's inputs.
        let main_in = self.in_ch.first().map_or(0, |&c| c as usize);
        for i in 0..main_in {
            let d = &mut self.in_bufs[i][..n];
            if i < a.inputs.len() {
                d.copy_from_slice(a.input(i));
            } else {
                d.fill(0.0);
            }
        }
        // The first output bus renders straight into the graph's buffers.
        let main_out = self.out_ch.first().map_or(0, |&c| c as usize);
        for i in 0..main_out {
            self.out_ptrs[i] = if i < a.outputs.len() { a.outputs[i] } else { self.out_bufs[i].as_mut_ptr() };
        }
        // State transfers and latency restarts run between blocks. Leave queued edits
        // intact and keep the other branches running while this instance is busy.
        let Ok(mut pending) = self.shared.processing.try_lock() else {
            for i in 0..a.outputs.len() {
                a.output(i).fill(0.0);
            }
            return;
        };
        while let Ok((id, v)) = pending.pop() {
            self.params_in.add(id, 0, v);
        }
        self.events.clear();
        self.events_out.clear();
        for ev in a.midi_in {
            midi_event(ev, n, &mut self.events, &mut self.params_in, &self.midi_map, &mut self.to_ui);
        }
        let t = a.transport;
        let ppq = t.ppq();
        let bar = t.num.max(1) as f64 * 4.0 / t.den.max(1) as f64;
        let c = &mut self.ctx;
        c.state = CTX_TEMPO_VALID | CTX_TIME_SIG_VALID | CTX_PROJECT_MUSIC_VALID | CTX_BAR_VALID | CTX_CONT_TIME_VALID | if t.playing { CTX_PLAYING } else { 0 };
        c.sample_rate = t.sample_rate;
        c.project_time_samples = t.sample_pos;
        c.continuous_time_samples = self.clock;
        c.project_time_music = ppq;
        c.bar_position_music = (ppq / bar).floor() * bar;
        c.tempo = t.tempo;
        c.time_sig_numerator = t.num;
        c.time_sig_denominator = t.den;
        self.clock += n as i64;
        for b in &mut self.out_buses {
            b.silence_flags = 0;
        }
        let mut data = ProcessData {
            process_mode: MODE_REALTIME,
            sample_size: SAMPLE_32,
            num_samples: n as i32,
            num_inputs: self.in_buses.len() as i32,
            num_outputs: self.out_buses.len() as i32,
            inputs: self.in_buses.as_mut_ptr(),
            outputs: self.out_buses.as_mut_ptr(),
            in_params: self.params_in.ptr(),
            out_params: self.params_out.ptr(),
            in_events: self.events.ptr(),
            out_events: self.events_out.ptr(),
            context: &mut self.ctx,
        };
        let p = &self.inst.processor;
        unsafe { (p.vt().process)(p.ptr(), &mut data) };
        self.params_in.clear();
        for (id, v) in self.params_out.last_values() {
            let _ = self.to_ui.push((id, v));
        }
        self.params_out.clear();
        for i in main_out..a.outputs.len() {
            a.output(i).fill(0.0);
        }
    }

    fn drain_midi(&mut self, out: &mut [MidiEvent]) -> usize {
        let mut n = 0;
        for e in self.events_out.events() {
            if n >= out.len() {
                break;
            }
            let frame = e.sample_offset.max(0) as u32;
            let (status, d1, d2, len) = unsafe {
                match e.kind {
                    EVENT_NOTE_ON => {
                        let b = e.body.note_on;
                        let vel = (b.velocity * 127.0).round().clamp(0.0, 127.0) as u8;
                        // Note-on with velocity 0 is a note-off in MIDI and for receivers.
                        let status = if vel == 0 { 0x80 } else { 0x90 } | (b.channel as u8 & 0x0F);
                        (status, b.pitch as u8 & 0x7F, vel, 3)
                    }
                    EVENT_NOTE_OFF => {
                        let b = e.body.note_off;
                        (0x80 | (b.channel as u8 & 0x0F), b.pitch as u8 & 0x7F, (b.velocity * 127.0).round().clamp(0.0, 127.0) as u8, 3)
                    }
                    EVENT_POLY_PRESSURE => {
                        let b = e.body.poly;
                        (0xA0 | (b.channel as u8 & 0x0F), b.pitch as u8 & 0x7F, (b.pressure * 127.0).round().clamp(0.0, 127.0) as u8, 3)
                    }
                    EVENT_MIDI_CC_OUT => match legacy_midi_cc(e.body.midi_cc) {
                        Some(bytes) => bytes,
                        None => continue,
                    },
                    _ => continue,
                }
            };
            out[n] = MidiEvent { frame, len, data: [status, d1, d2] };
            n += 1;
        }
        self.events_out.clear();
        n
    }

    fn set_parameter(&mut self, index: i32, value: f32) {
        if let Some(&id) = usize::try_from(index).ok().and_then(|i| self.param_ids.get(i)) {
            self.params_in.add(id, 0, value as f64);
            let _ = self.to_ui.push((id, value as f64));
        }
    }
}

/// Turns a LegacyMIDICCOutEvent body into a MIDI message and its byte length:
/// 0-127 CC, 128 channel pressure, 129 pitch bend (value = LSB, value2 = MSB),
/// 130 program change, 131 poly pressure (value = pitch, value2 = pressure), and the
/// channel/system messages up to 140.
fn legacy_midi_cc(b: MidiCcOut) -> Option<(u8, u8, u8, u8)> {
    let ch = b.channel & 0x0F;
    let v = b.value & 0x7F;
    let v2 = b.value2 & 0x7F;
    match b.control_number {
        0..=127 => Some((0xB0 | ch, b.control_number, v, 3)),
        128 => Some((0xD0 | ch, v, 0, 2)),
        129 => Some((0xE0 | ch, v, v2, 3)),
        130 => Some((0xC0 | ch, v, 0, 2)),
        131 => Some((0xA0 | ch, v, v2, 3)),
        132 => Some((0xF1, v, 0, 2)),
        133 => Some((0xF3, v, 0, 2)),
        134 => Some((0xF2, v, v2, 3)),
        136 => Some((0xF6, 0, 0, 1)),
        137 => Some((0xFA, 0, 0, 1)),
        138 => Some((0xFB, 0, 0, 1)),
        139 => Some((0xFC, 0, 0, 1)),
        140 => Some((0xFE, 0, 0, 1)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vst3_legacy_midi_cc_events_become_midi_messages() {
        assert_eq!(legacy_midi_cc(MidiCcOut { control_number: 7, channel: 2, value: 100, value2: 0 }), Some((0xB2, 7, 100, 3)));
        assert_eq!(legacy_midi_cc(MidiCcOut { control_number: 128, channel: 0, value: 64, value2: 0 }), Some((0xD0, 64, 0, 2)));
        // Pitch bend: value is the low 7 bits, value2 the high 7 bits.
        assert_eq!(legacy_midi_cc(MidiCcOut { control_number: 129, channel: 15, value: 5, value2: 96 }), Some((0xEF, 5, 96, 3)));
        assert_eq!(legacy_midi_cc(MidiCcOut { control_number: 130, channel: 1, value: 12, value2: 0 }), Some((0xC1, 12, 0, 2)));
        assert_eq!(legacy_midi_cc(MidiCcOut { control_number: 131, channel: 0, value: 60, value2: 99 }), Some((0xA0, 60, 99, 3)));
        assert_eq!(legacy_midi_cc(MidiCcOut { control_number: 139, channel: 0, value: 0, value2: 0 }), Some((0xFC, 0, 0, 1)));
        assert_eq!(legacy_midi_cc(MidiCcOut { control_number: 255, channel: 0, value: 0, value2: 0 }), None);
        // System messages 132-140 and the 7-bit masks on channel/data bytes.
        let m = |control_number, channel, value, value2| MidiCcOut { control_number, channel, value, value2 };
        assert_eq!(legacy_midi_cc(m(7, 0xFF, 0xFF, 0x81)), Some((0xBF, 7, 0x7F, 3)));
        assert_eq!(legacy_midi_cc(m(128, 0x12, 0xFF, 0x7F)), Some((0xD2, 0x7F, 0, 2)));
        assert_eq!(legacy_midi_cc(m(132, 0, 9, 0)), Some((0xF1, 9, 0, 2)));
        assert_eq!(legacy_midi_cc(m(133, 0, 9, 0)), Some((0xF3, 9, 0, 2)));
        assert_eq!(legacy_midi_cc(m(134, 0, 1, 2)), Some((0xF2, 1, 2, 3)));
        assert_eq!(legacy_midi_cc(m(135, 0, 0, 0)), None);
        assert_eq!(legacy_midi_cc(m(136, 0, 0, 0)), Some((0xF6, 0, 0, 1)));
        assert_eq!(legacy_midi_cc(m(137, 0, 0, 0)), Some((0xFA, 0, 0, 1)));
        assert_eq!(legacy_midi_cc(m(138, 0, 0, 0)), Some((0xFB, 0, 0, 1)));
        assert_eq!(legacy_midi_cc(m(140, 0, 0, 0)), Some((0xFE, 0, 0, 1)));
        assert_eq!(legacy_midi_cc(m(141, 0, 0, 0)), None);
    }

    #[test]
    fn bus_tables_lay_out_channel_pointers_in_bus_order() {
        let mut ptrs = [1 as *mut f32, 2 as *mut f32, 3 as *mut f32, 4 as *mut f32];
        let base = ptrs.as_mut_ptr();
        let buses = bus_table(&[2, 0, 1], &mut ptrs);
        assert_eq!(buses.len(), 3);
        assert_eq!(buses.iter().map(|b| b.num_channels).collect::<Vec<_>>(), vec![2, 0, 1]);
        assert!(buses.iter().all(|b| b.silence_flags == 0));
        assert_eq!(buses[0].buffers, base);
        assert_eq!(buses[1].buffers, unsafe { base.add(2) });
        assert_eq!(buses[2].buffers, unsafe { base.add(2) });
        let empty = bus_table(&[], &mut ptrs);
        assert!(empty.is_empty());
    }
}
