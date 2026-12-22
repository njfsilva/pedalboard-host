//! Real-time audio engine.
//!
//! The UI thread compiles the patch into a `Plan` (processing order, buffer pool and pointer
//! tables) and hands it to the audio thread through a lock-free queue. The audio callback never
//! allocates, never blocks and never frees: replaced plans travel back to the UI thread to be
//! dropped there.

pub mod asio;
pub mod bridge;
pub mod latency;
mod mixed;
pub mod wasapi;

use crate::settings::AudioConfig;
use std::cell::{Cell, UnsafeCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const MIDI_CAP: usize = 1024;
pub const OSC_CAP: usize = 256;
/// MIDI a plugin may hand back in one block (routed onwards, never allocated in the callback).
pub const MIDI_OUT_CAP: usize = 256;

thread_local! {
    static AUDIO_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// True while running inside an audio callback (plugins ask via "process level").
pub fn in_audio_thread() -> bool {
    AUDIO_THREAD.with(|c| c.get())
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MidiEvent {
    pub frame: u32,
    pub len: u8,
    pub data: [u8; 3],
}

impl MidiEvent {
    pub fn new(bytes: &[u8]) -> Option<MidiEvent> {
        if bytes.is_empty() || bytes.len() > 3 || bytes[0] < 0x80 {
            return None;
        }
        let mut data = [0u8; 3];
        data[..bytes.len()].copy_from_slice(bytes);
        Some(MidiEvent { frame: 0, len: bytes.len() as u8, data })
    }
    pub fn status(&self) -> u8 {
        self.data[0] & 0xF0
    }
    /// 1..=16 for channel messages. System messages (status ≥ 0xF0) are 0, as JUCE's getChannel.
    pub fn channel(&self) -> u8 {
        if self.data[0] >= 0xF0 { 0 } else { (self.data[0] & 0x0F) + 1 }
    }
}

/// A plugin's MIDI-channel filter (0 = every channel). System messages pass only on Omni,
/// matching BypassableInstance::processBlock (source, and the same test at 0x1400b8e10).
pub fn allows_channel(filter: u8, ev: &MidiEvent) -> bool {
    filter == 0 || ev.channel() == filter
}

/// A float for a parameter mapping, or a MIDI message for an instrument registered at this address.
pub const OSC_FLOAT: u8 = 0;
pub const OSC_MIDI: u8 = 1;

#[derive(Clone, Copy, Debug, Default)]
pub struct OscEvent {
    pub hash: u64,
    pub index: u16,
    pub kind: u8,
    pub value: f32,
    pub midi: [u8; 3],
}

impl OscEvent {
    pub fn float(hash: u64, index: u16, value: f32) -> Self {
        OscEvent { hash, index, kind: OSC_FLOAT, value, midi: [0; 3] }
    }
    pub fn midi(hash: u64, bytes: [u8; 3]) -> Self {
        OscEvent { hash, index: 0, kind: OSC_MIDI, value: 0.0, midi: bytes }
    }
}

pub fn osc_hash(addr: &str) -> u64 {
    // FNV-1a: stable, allocation free, good enough for a handful of addresses.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in addr.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[derive(Clone, Copy, Debug)]
pub struct Transport {
    pub playing: bool,
    pub tempo: f64,
    pub sample_pos: i64,
    pub sample_rate: f64,
    pub num: i32,
    pub den: i32,
}

impl Transport {
    pub fn ppq(&self) -> f64 {
        self.sample_pos as f64 / self.sample_rate * self.tempo / 60.0
    }
}

pub struct ProcessArgs<'a> {
    pub inputs: &'a [*const f32],
    pub outputs: &'a [*mut f32],
    pub frames: usize,
    pub midi_in: &'a [MidiEvent],
    pub transport: &'a Transport,
}

impl<'a> ProcessArgs<'a> {
    #[inline]
    pub fn input(&self, i: usize) -> &[f32] {
        unsafe { std::slice::from_raw_parts(self.inputs[i], self.frames) }
    }
    /// Each output channel is a distinct buffer; callers must not hold two views of one channel.
    #[inline]
    #[allow(clippy::mut_from_ref)]
    pub fn output(&self, i: usize) -> &mut [f32] {
        unsafe { std::slice::from_raw_parts_mut(self.outputs[i], self.frames) }
    }
}

pub trait Processor: Send {
    /// Called on the UI thread while the node isn't running.
    fn prepare(&mut self, sample_rate: f64, max_block: usize);
    fn process(&mut self, a: &ProcessArgs);
    /// Called on the audio thread for MIDI/OSC mappings (value 0..1).
    fn set_parameter(&mut self, _index: i32, _value: f32) {}
    /// MIDI the plugin produced during the last `process`, copied into `out`. No allocation.
    fn drain_midi(&mut self, _out: &mut [MidiEvent]) -> usize {
        0
    }
}

/// A node shared between the UI (identity, bypass flag) and the audio thread (processor).
pub struct NodeCell {
    pub id: u32,
    pub bypass: AtomicBool,
    proc_: UnsafeCell<Option<Box<dyn Processor>>>,
}

unsafe impl Sync for NodeCell {}
unsafe impl Send for NodeCell {}

impl NodeCell {
    pub fn new(id: u32, p: Option<Box<dyn Processor>>) -> Arc<NodeCell> {
        Arc::new(NodeCell { id, bypass: AtomicBool::new(false), proc_: UnsafeCell::new(p) })
    }

    /// # Safety
    /// Only while no running plan contains this node (device stopped or node not yet added),
    /// or from the audio thread itself.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn processor(&self) -> Option<&mut Box<dyn Processor>> {
        (*self.proc_.get()).as_mut()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepKind {
    Proc,
    AudioIn,
    AudioOut,
    MidiIn,
    OscIn,
}

pub struct NodeDesc {
    pub cell: Arc<NodeCell>,
    pub kind: StepKind,
    pub ins: usize,
    pub outs: usize,
    /// 0 = every MIDI channel (Omni).
    pub midi_channel: u8,
    /// Hash of the OSC address that delivers MIDI notes to this plugin; unused when `has_osc_midi` is false.
    pub osc_midi: u64,
    pub has_osc_midi: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MidiMap {
    pub node: u32,
    pub param: i32,
    pub cc: u8,
    pub channel: u8,
    pub latch: bool,
    pub lower: f32,
    pub upper: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OscMap {
    pub node: u32,
    pub param: i32,
    /// Which float in the OSC message drives the parameter (OscMapping parameterIndex, 0x140058ef0).
    pub index: u16,
    pub address: String,
}

pub const MIDI_PIN: u32 = 0x1000;

#[derive(Default)]
pub struct GraphDesc {
    pub nodes: Vec<NodeDesc>,
    /// (src node, src channel, dst node, dst channel); MIDI uses channel 0x1000.
    pub conns: Vec<(u32, u32, u32, u32)>,
    pub midi_maps: Vec<MidiMap>,
    pub osc_maps: Vec<OscMap>,
}

struct Step {
    cell: Arc<NodeCell>,
    kind: StepKind,
    /// Per input channel: source buffers (0 = silent).
    sources: Vec<Vec<usize>>,
    mix: Vec<usize>,
    in_ptrs: Vec<*const f32>,
    out_ptrs: Vec<*mut f32>,
    outs: Vec<usize>,
    gets_midi: bool,
    midi_channel: u8,
    midi_from: Vec<usize>,
    osc_midi: u64,
    has_osc_midi: bool,
    midi_out: Vec<MidiEvent>,
}

struct ActiveMap {
    step: usize,
    m: MidiMap,
    toggled: bool,
}

pub struct Plan {
    steps: Vec<Step>,
    pool: Vec<f32>,
    max_block: usize,
    dev_in: Vec<usize>,
    dev_out: Vec<(Vec<usize>, usize)>,
    maps: Vec<ActiveMap>,
    osc: Vec<(usize, u64, i32, u16)>,
    scratch: Vec<MidiEvent>,
}

unsafe impl Send for Plan {}

impl Plan {
    /// Compiles a graph. `dev_ins`/`dev_outs` are the active device channel counts.
    pub fn build(g: &GraphDesc, max_block: usize, dev_ins: usize, dev_outs: usize) -> Box<Plan> {
        let max_block = max_block.max(16);
        let idx: HashMap<u32, usize> = g.nodes.iter().enumerate().map(|(i, n)| (n.cell.id, i)).collect();
        // Topological order (Kahn). Edges that would form a loop are ignored.
        let n = g.nodes.len();
        let mut indeg = vec![0usize; n];
        let mut adj = vec![Vec::new(); n];
        for &(s, _, d, _) in &g.conns {
            if let (Some(&a), Some(&b)) = (idx.get(&s), idx.get(&d)) {
                if a != b {
                    adj[a].push(b);
                    indeg[b] += 1;
                }
            }
        }
        let mut order: Vec<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
        let mut head = 0;
        while head < order.len() {
            let a = order[head];
            head += 1;
            for &b in &adj[a] {
                indeg[b] -= 1;
                if indeg[b] == 0 {
                    order.push(b);
                }
            }
        }
        let placed: Vec<bool> = {
            let mut p = vec![false; n];
            order.iter().for_each(|&i| p[i] = true);
            p
        };
        let pos_of: Vec<usize> = {
            let mut p = vec![usize::MAX; n];
            for (k, &i) in order.iter().enumerate() {
                p[i] = k;
            }
            p
        };

        // Buffer 0 is always silent; every output channel gets its own buffer.
        let mut nbuf = 1usize;
        let mut out_buf: Vec<Vec<usize>> = Vec::with_capacity(n);
        for nd in &g.nodes {
            let outs = if nd.kind == StepKind::AudioIn { dev_ins } else { nd.outs };
            out_buf.push((0..outs).map(|k| nbuf + k).collect());
            nbuf += outs;
        }
        let mut steps = Vec::new();
        let mut dev_out: Vec<(Vec<usize>, usize)> = vec![(Vec::new(), 0); dev_outs];
        let mut dev_in = Vec::new();
        for &i in &order {
            let nd = &g.nodes[i];
            let ins = if nd.kind == StepKind::AudioOut { dev_outs } else { nd.ins };
            let mut sources = vec![Vec::new(); ins];
            let mut gets_midi = false;
            let mut midi_from = Vec::new();
            for &(s, sc, d, dc) in &g.conns {
                if d != nd.cell.id {
                    continue;
                }
                let Some(&si) = idx.get(&s) else { continue };
                if !placed[si] || pos_of[si] >= pos_of[i] {
                    continue;
                }
                if dc == MIDI_PIN || sc == MIDI_PIN {
                    if dc == MIDI_PIN && sc == MIDI_PIN {
                        if g.nodes[si].kind == StepKind::MidiIn {
                            gets_midi = true;
                        } else {
                            midi_from.push(pos_of[si]);
                        }
                    }
                    continue;
                }
                if let (Some(src), Some(list)) = (out_buf[si].get(sc as usize), sources.get_mut(dc as usize)) {
                    list.push(*src);
                }
            }
            let mut mix = vec![0usize; ins];
            for (ch, list) in sources.iter().enumerate() {
                if list.len() > 1 {
                    mix[ch] = nbuf;
                    nbuf += 1;
                }
            }
            if nd.kind == StepKind::AudioOut {
                for (ch, list) in sources.iter().enumerate() {
                    dev_out[ch] = (list.clone(), mix[ch]);
                }
            }
            if nd.kind == StepKind::AudioIn {
                dev_in = out_buf[i].clone();
            }
            steps.push(Step {
                cell: nd.cell.clone(),
                kind: nd.kind,
                sources,
                mix,
                in_ptrs: Vec::new(),
                out_ptrs: Vec::new(),
                outs: out_buf[i].clone(),
                gets_midi,
                midi_channel: nd.midi_channel,
                midi_from,
                osc_midi: nd.osc_midi,
                has_osc_midi: nd.has_osc_midi,
                midi_out: Vec::with_capacity(MIDI_OUT_CAP),
            });
        }
        let mut pool = vec![0.0f32; nbuf * max_block];
        let base = pool.as_mut_ptr();
        let ptr = |b: usize| unsafe { base.add(b * max_block) };
        for st in &mut steps {
            st.in_ptrs = st
                .sources
                .iter()
                .zip(&st.mix)
                .map(|(l, &m)| match l.len() {
                    0 => ptr(0) as *const f32,
                    1 => ptr(l[0]) as *const f32,
                    _ => ptr(m) as *const f32,
                })
                .collect();
            st.out_ptrs = st.outs.iter().map(|&b| ptr(b)).collect();
        }
        let step_of: HashMap<u32, usize> = steps.iter().enumerate().map(|(k, s)| (s.cell.id, k)).collect();
        let maps = g
            .midi_maps
            .iter()
            .filter_map(|m| step_of.get(&m.node).map(|&step| ActiveMap { step, m: *m, toggled: false }))
            .collect();
        let osc = g
            .osc_maps
            .iter()
            .filter_map(|m| step_of.get(&m.node).map(|&s| (s, osc_hash(&m.address), m.param, m.index)))
            .collect();
        Box::new(Plan { steps, pool, max_block, dev_in, dev_out, maps, osc, scratch: Vec::with_capacity(MIDI_CAP) })
    }

    #[inline]
    fn buf(&mut self, b: usize) -> *mut f32 {
        unsafe { self.pool.as_mut_ptr().add(b * self.max_block) }
    }

    fn set_param(&mut self, step: usize, param: i32, value: f32) {
        let st = &self.steps[step];
        if param == -1 {
            // Mapping index -1 is the bypass switch (0x140042290: on above 0.5).
            st.cell.bypass.store(value > 0.5, Ordering::Relaxed);
        } else if let Some(p) = unsafe { st.cell.processor() } {
            p.set_parameter(param, value);
        }
    }

    fn apply_midi_maps(&mut self, events: &[MidiEvent]) {
        for ev in events {
            if ev.status() != 0xB0 {
                continue;
            }
            let (cc, val, ch) = (ev.data[1], ev.data[2] as i32, ev.channel());
            for k in 0..self.maps.len() {
                let am = &mut self.maps[k];
                if am.m.cc != cc || (am.m.channel != 0 && am.m.channel != ch) {
                    continue;
                }
                // MidiMapping::ccReceived (0x140052ba0).
                let v = if am.m.latch {
                    if val == 0 {
                        continue;
                    }
                    am.toggled = !am.toggled;
                    if am.toggled { 1.0 } else { 0.0 }
                } else {
                    val as f32 / 127.0
                };
                let value = am.m.lower + (am.m.upper - am.m.lower) * v;
                let (step, param) = (am.step, am.m.param);
                self.set_param(step, param, value);
            }
        }
    }

    fn run(&mut self, frames: usize, t: &Transport, midi: &[MidiEvent], osc_midi: &[(u64, MidiEvent)]) {
        let mb = self.max_block;
        let Plan { steps, scratch, pool, .. } = self;
        for s in steps.iter_mut() {
            s.midi_out.clear();
        }
        for si in 0..steps.len() {
            scratch.clear();
            let ch = steps[si].midi_channel;
            if steps[si].gets_midi {
                push_midi(scratch, midi, ch);
            }
            for k in 0..steps[si].midi_from.len() {
                let src = steps[si].midi_from[k];
                let n = steps[src].midi_out.len();
                for j in 0..n {
                    if scratch.len() >= MIDI_CAP {
                        break;
                    }
                    let ev = steps[src].midi_out[j];
                    if allows_channel(ch, &ev) {
                        scratch.push(ev);
                    }
                }
            }
            if steps[si].has_osc_midi {
                let hash = steps[si].osc_midi;
                for (h, ev) in osc_midi {
                    if *h == hash {
                        push_midi(scratch, std::slice::from_ref(ev), ch);
                    }
                }
            }
            // Sum inputs that have more than one source.
            for ch_i in 0..steps[si].sources.len() {
                if steps[si].sources[ch_i].len() > 1 {
                    let dst = unsafe { pool.as_mut_ptr().add(steps[si].mix[ch_i] * mb) };
                    let base = pool.as_ptr();
                    let d = unsafe { std::slice::from_raw_parts_mut(dst, frames) };
                    d.fill(0.0);
                    for &s in &steps[si].sources[ch_i] {
                        let src = unsafe { std::slice::from_raw_parts(base.add(s * mb), frames) };
                        d.iter_mut().zip(src).for_each(|(a, b)| *a += *b);
                    }
                }
            }
            let st = &mut steps[si];
            if st.kind != StepKind::Proc {
                continue;
            }
            let args = ProcessArgs {
                inputs: &st.in_ptrs,
                outputs: &st.out_ptrs,
                frames,
                midi_in: scratch,
                transport: t,
            };
            let bypassed = st.cell.bypass.load(Ordering::Relaxed);
            if bypassed {
                for (o, &op) in st.out_ptrs.iter().enumerate() {
                    let d = unsafe { std::slice::from_raw_parts_mut(op, frames) };
                    match st.in_ptrs.get(o) {
                        Some(&ip) => d.copy_from_slice(unsafe { std::slice::from_raw_parts(ip, frames) }),
                        None => d.fill(0.0),
                    }
                }
            } else if let Some(p) = unsafe { st.cell.processor() } {
                p.process(&args);
                let mut produced = [MidiEvent::default(); MIDI_OUT_CAP];
                let n = p.drain_midi(&mut produced);
                st.midi_out.extend_from_slice(&produced[..n.min(MIDI_OUT_CAP)]);
            }
        }
    }
}

fn push_midi(dst: &mut Vec<MidiEvent>, src: &[MidiEvent], channel: u8) {
    for ev in src {
        if dst.len() >= MIDI_CAP {
            break;
        }
        if allows_channel(channel, ev) {
            dst.push(*ev);
        }
    }
}

/// State visible to the UI without locking.
pub struct Shared {
    pub cpu: AtomicU32,
    pub playing: AtomicBool,
    pub tempo: AtomicU64,
    pub rtz: AtomicBool,
    pub sample_pos: AtomicI64,
    pub callbacks: AtomicU64,
    /// Samples left of the output test tone. The audio thread counts it down.
    pub tone_left: AtomicU32,
}

impl Shared {
    pub fn tempo(&self) -> f64 {
        f64::from_bits(self.tempo.load(Ordering::Relaxed))
    }
    pub fn set_tempo(&self, bpm: f64) {
        self.tempo.store(bpm.to_bits(), Ordering::Relaxed);
    }
}

pub struct AudioRuntime {
    plan: Box<Plan>,
    plan_rx: rtrb::Consumer<Box<Plan>>,
    garbage_tx: rtrb::Producer<Box<Plan>>,
    midi_rx: rtrb::Consumer<MidiEvent>,
    osc_rx: rtrb::Consumer<OscEvent>,
    shared: Arc<Shared>,
    pub sample_rate: f64,
    midi: Vec<MidiEvent>,
    osc_midi: Vec<(u64, MidiEvent)>,
    load: f32,
    tone_phase: f64,
}

impl AudioRuntime {
    fn take_new_plans(&mut self) {
        while let Ok(p) = self.plan_rx.pop() {
            let old = std::mem::replace(&mut self.plan, p);
            if let Err(rtrb::PushError::Full(old)) = self.garbage_tx.push(old) {
                // Never free on the audio thread; leaking a rare overflow is the lesser evil.
                std::mem::forget(old);
            }
        }
    }

    /// Runs the patch for one device callback. `ins`/`outs` point to `frames` f32 samples each.
    ///
    /// # Safety
    /// Every pointer must be valid for `frames` samples.
    pub unsafe fn process(&mut self, ins: &[*const f32], outs: &[*mut f32], frames: usize) {
        let started = Instant::now();
        AUDIO_THREAD.with(|c| c.set(true));
        set_denormals_off();
        self.take_new_plans();
        self.midi.clear();
        while let Ok(ev) = self.midi_rx.pop() {
            if self.midi.len() < MIDI_CAP {
                self.midi.push(ev);
            }
        }
        let plan = &mut *self.plan;
        plan.apply_midi_maps(&self.midi);
        self.osc_midi.clear();
        while let Ok(o) = self.osc_rx.pop() {
            if o.kind == OSC_MIDI {
                if self.osc_midi.len() < OSC_CAP {
                    if let Some(ev) = MidiEvent::new(&o.midi) {
                        self.osc_midi.push((o.hash, ev));
                    }
                }
                continue;
            }
            for k in 0..plan.osc.len() {
                let (step, hash, param, index) = plan.osc[k];
                if hash == o.hash && index == o.index {
                    plan.set_param(step, param, o.value);
                }
            }
        }
        let n_osc = self.osc_midi.len().min(64);
        let mut osc_packed = [(0u64, MidiEvent::default()); 64];
        osc_packed[..n_osc].copy_from_slice(&self.osc_midi[..n_osc]);
        let sh = &self.shared;
        if sh.rtz.swap(false, Ordering::Relaxed) {
            sh.sample_pos.store(0, Ordering::Relaxed);
        }
        let playing = sh.playing.load(Ordering::Relaxed);
        let mut t = Transport {
            playing,
            tempo: sh.tempo().clamp(1.0, 999.0),
            sample_pos: sh.sample_pos.load(Ordering::Relaxed),
            sample_rate: self.sample_rate,
            num: 4,
            den: 4,
        };
        let mb = plan.max_block;
        let mut done = 0;
        while done < frames {
            let n = mb.min(frames - done);
            for k in 0..plan.dev_in.len() {
                let d = std::slice::from_raw_parts_mut(plan.buf(plan.dev_in[k]), n);
                match ins.get(k) {
                    Some(&p) => d.copy_from_slice(std::slice::from_raw_parts(p.add(done), n)),
                    None => d.fill(0.0),
                }
            }
            let midi: &[MidiEvent] = if done == 0 { &self.midi } else { &[] };
            let osc: &[(u64, MidiEvent)] = if done == 0 { &osc_packed[..n_osc] } else { &[] };
            plan.run(n, &t, midi, osc);
            let base = plan.pool.as_ptr();
            for (k, &op) in outs.iter().enumerate() {
                let d = std::slice::from_raw_parts_mut(op.add(done), n);
                match plan.dev_out.get(k) {
                    Some((srcs, mix)) if !srcs.is_empty() => {
                        let b = if srcs.len() == 1 { srcs[0] } else { *mix };
                        d.copy_from_slice(std::slice::from_raw_parts(base.add(b * mb), n));
                    }
                    _ => d.fill(0.0),
                }
            }
            if playing {
                t.sample_pos += n as i64;
            }
            done += n;
        }
        mix_test_tone(outs, frames, &mut self.tone_phase, &sh.tone_left, self.sample_rate);
        if playing {
            sh.sample_pos.store(t.sample_pos, Ordering::Relaxed);
        }
        let budget = frames as f64 / self.sample_rate;
        let used = started.elapsed().as_secs_f64();
        let inst = (used / budget.max(1e-6)) as f32;
        self.load = if inst > self.load { inst } else { self.load * 0.9 + inst * 0.1 };
        sh.cpu.store(self.load.to_bits(), Ordering::Relaxed);
        sh.callbacks.fetch_add(1, Ordering::Relaxed);
    }
}

/// A short 440 Hz tone through every output, counted down by the audio thread (no locks).
/// The original's Test button plays a tone; the frequency and length are estimated.
fn mix_test_tone(outs: &[*mut f32], frames: usize, phase: &mut f64, left: &AtomicU32, sample_rate: f64) {
    let mut n = left.load(Ordering::Relaxed) as usize;
    if n == 0 || frames == 0 || outs.is_empty() {
        return;
    }
    n = n.min(frames);
    let step = std::f64::consts::TAU * 440.0 / sample_rate.max(1.0);
    for i in 0..n {
        let s = (*phase).sin() as f32 * 0.2;
        *phase += step;
        for &op in outs {
            unsafe { *op.add(i) += s };
        }
    }
    if *phase > std::f64::consts::TAU * 64.0 {
        *phase %= std::f64::consts::TAU;
    }
    left.store((left.load(Ordering::Relaxed) as usize - n) as u32, Ordering::Relaxed);
}

#[inline]
fn set_denormals_off() {
    #[cfg(target_arch = "x86_64")]
    #[allow(deprecated)]
    unsafe {
        use std::arch::x86_64::{_mm_getcsr, _mm_setcsr};
        _mm_setcsr(_mm_getcsr() | 0x8040);
    }
}

#[derive(Clone, Debug, Default)]
pub struct DeviceInfo {
    pub name: String,
    pub backend: String,
    pub sample_rate: f64,
    pub block: usize,
    pub in_names: Vec<String>,
    pub out_names: Vec<String>,
    pub active_ins: Vec<u32>,
    pub active_outs: Vec<u32>,
    pub rates: Vec<f64>,
    pub blocks: Vec<u32>,
    pub in_latency: u32,
    pub out_latency: u32,
    pub mixed: Option<Arc<bridge::Timing>>,
}

pub enum Device {
    Asio(asio::AsioDevice),
    Cpal(wasapi::CpalDevice),
    Mixed(mixed::MixedDevice),
}

pub struct Engine {
    pub runtime: Arc<Mutex<AudioRuntime>>,
    plan_tx: rtrb::Producer<Box<Plan>>,
    garbage_rx: rtrb::Consumer<Box<Plan>>,
    pub midi_tx: Arc<Mutex<rtrb::Producer<MidiEvent>>>,
    pub osc_tx: Arc<Mutex<rtrb::Producer<OscEvent>>>,
    pub shared: Arc<Shared>,
    pub device: Option<Device>,
    pub info: Option<DeviceInfo>,
    pub running: bool,
}

impl Engine {
    pub fn new() -> Engine {
        let (plan_tx, plan_rx) = rtrb::RingBuffer::new(32);
        let (garbage_tx, garbage_rx) = rtrb::RingBuffer::new(64);
        let (midi_tx, midi_rx) = rtrb::RingBuffer::new(4096);
        let (osc_tx, osc_rx) = rtrb::RingBuffer::new(1024);
        let shared = Arc::new(Shared {
            cpu: AtomicU32::new(0),
            playing: AtomicBool::new(false),
            tempo: AtomicU64::new(120f64.to_bits()),
            rtz: AtomicBool::new(false),
            sample_pos: AtomicI64::new(0),
            callbacks: AtomicU64::new(0),
            tone_left: AtomicU32::new(0),
        });
        let rt = AudioRuntime {
            plan: Plan::build(&GraphDesc::default(), 512, 0, 0),
            plan_rx,
            garbage_tx,
            midi_rx,
            osc_rx,
            shared: shared.clone(),
            sample_rate: 44100.0,
            midi: Vec::with_capacity(MIDI_CAP),
            osc_midi: Vec::with_capacity(OSC_CAP),
            load: 0.0,
            tone_phase: 0.0,
        };
        Engine {
            runtime: Arc::new(Mutex::new(rt)),
            plan_tx,
            garbage_rx,
            midi_tx: Arc::new(Mutex::new(midi_tx)),
            osc_tx: Arc::new(Mutex::new(osc_tx)),
            shared,
            device: None,
            info: None,
            running: false,
        }
    }

    /// Plays the Audio Settings test tone: about half a second of 440 Hz on the running output.
    pub fn play_test_tone(&self) {
        let n = (self.sample_rate() * 0.5) as u32;
        self.shared.tone_left.store(n.max(1), Ordering::Relaxed);
    }

    pub fn sample_rate(&self) -> f64 {
        self.info.as_ref().map_or(44100.0, |i| i.sample_rate)
    }

    pub fn block(&self) -> usize {
        self.info.as_ref().map_or(512, |i| i.block)
    }

    pub fn active_ins(&self) -> usize {
        self.info.as_ref().map_or(2, |i| i.active_ins.len())
    }

    pub fn active_outs(&self) -> usize {
        self.info.as_ref().map_or(2, |i| i.active_outs.len())
    }

    pub fn cpu(&self) -> f32 {
        f32::from_bits(self.shared.cpu.load(Ordering::Relaxed))
    }

    pub fn mixed_delay(&self) -> Option<bridge::Delay> {
        match self.device.as_ref()? {
            Device::Mixed(d) => d.delay(self.info.as_ref()?),
            Device::Cpal(d) => d.delay(),
            _ => None,
        }
    }

    /// Opens (but doesn't start) the configured device.
    pub fn open(&mut self, cfg: &AudioConfig, hwnd: isize) -> Result<DeviceInfo, String> {
        self.close();
        let (dev, info) = if cfg.input_asio() != cfg.output_asio() {
            let (d, i) = mixed::MixedDevice::open(cfg, hwnd, self.runtime.clone())?;
            (Device::Mixed(d), i)
        } else if cfg.output_asio() {
            let (d, i) = asio::AsioDevice::open(cfg, asio::Use::Duplex, hwnd, self.runtime.clone())?;
            (Device::Asio(d), i)
        } else {
            let (d, i) = wasapi::CpalDevice::open(cfg, self.runtime.clone())?;
            (Device::Cpal(d), i)
        };
        if let Ok(mut rt) = self.runtime.lock() {
            rt.sample_rate = info.sample_rate;
        }
        self.device = Some(dev);
        self.info = Some(info.clone());
        Ok(info)
    }

    pub fn start(&mut self) -> Result<(), String> {
        let r = match self.device.as_mut() {
            Some(Device::Asio(d)) => d.start(),
            Some(Device::Cpal(d)) => d.start(),
            Some(Device::Mixed(d)) => d.start(),
            None => Err("No audio device is open.".into()),
        };
        self.running = r.is_ok();
        if r.is_err() {
            self.close();
        }
        r
    }

    pub fn stop(&mut self) {
        self.device = None;
        self.running = false;
        self.shared.cpu.store(0, Ordering::Relaxed);
    }

    pub fn close(&mut self) {
        self.stop();
        self.info = None;
    }

    pub fn control_panel(&self) {
        match &self.device {
            Some(Device::Asio(d)) => d.control_panel(),
            Some(Device::Mixed(d)) => d.asio.control_panel(),
            _ => {}
        }
    }

    pub fn device_lost(&self) -> bool {
        match &self.device {
            Some(Device::Asio(_)) => asio::reset_requested(),
            Some(Device::Cpal(d)) => d.failed(),
            Some(Device::Mixed(d)) => d.device_lost(),
            None => false,
        }
    }

    pub fn set_plan(&mut self, plan: Box<Plan>) {
        if self.running {
            if let Err(rtrb::PushError::Full(p)) = self.plan_tx.push(plan) {
                if let Ok(mut rt) = self.runtime.lock() {
                    rt.take_new_plans();
                    rt.plan = p;
                }
            }
        } else if let Ok(mut rt) = self.runtime.lock() {
            rt.take_new_plans();
            rt.plan = plan;
        }
        self.collect_garbage();
    }

    pub fn collect_garbage(&mut self) {
        while let Ok(p) = self.garbage_rx.pop() {
            drop(p);
        }
    }
}
