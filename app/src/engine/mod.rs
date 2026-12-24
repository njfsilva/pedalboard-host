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
mod rt;
pub mod wasapi;
#[cfg(windows)]
mod wasapi_ll;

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

/// External audio pointers for one callback (or one plan block inside it): the device
/// inputs and outputs, and how far into the callback this block starts.
#[derive(Clone, Copy)]
struct ExtBuffers<'a> {
    ins: &'a [*const f32],
    outs: &'a [*mut f32],
    done: usize,
}

/// Resolves a plan buffer id to a pointer for this block without touching memory outside it.
/// 0 is silence, 1..=dev_channels are the device's input buffers, and the rest are pool
/// buffers. A pool output whose sole consumer is one device output is redirected straight to
/// the device's output buffer, so the last processor renders into the driver's buffer and the
/// callback skips its final copy. All pointers share the block's length.
#[inline]
#[allow(clippy::too_many_arguments)]
fn buf_ptr(id: usize, dev_channels: usize, pool: *const f32, mb: usize, redirect: &[usize], ext: ExtBuffers<'_>) -> *const f32 {
    if id == 0 {
        return pool;
    }
    if id <= dev_channels {
        return match ext.ins.get(id - 1) {
            Some(&p) if !p.is_null() => unsafe { p.add(ext.done) },
            _ => pool,
        };
    }
    let slot = id - dev_channels;
    let k = redirect.get(slot).copied().unwrap_or(usize::MAX);
    if k != usize::MAX {
        if let Some(&op) = ext.outs.get(k) {
            if !op.is_null() {
                return unsafe { op.add(ext.done) };
            }
        }
    }
    unsafe { pool.add(slot * mb) }
}

pub struct Plan {
    steps: Vec<Step>,
    pool: Vec<f32>,
    max_block: usize,
    /// Device input channel count used to number device-input buffers 1..=dev_channels.
    dev_channels: usize,
    dev_in: Vec<usize>,
    dev_out: Vec<(Vec<usize>, usize)>,
    /// Per pool buffer slot (buffer id = dev_channels + slot): the device output channel it is
    /// rendered into directly, or `usize::MAX` when it lives in the pool.
    redirect: Vec<usize>,
    maps: Vec<ActiveMap>,
    osc: Vec<(usize, u64, i32, u16)>,
    scratch: Vec<MidiEvent>,
    /// Reused for `Processor::drain_midi`; zeroed once here, never per block.
    midi_out: Vec<MidiEvent>,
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
        let pos_of: Vec<usize> = {
            let mut p = vec![usize::MAX; n];
            for (k, &i) in order.iter().enumerate() {
                p[i] = k;
            }
            p
        };

        // Slot 0 is always silent. Pool slot `s` has buffer id dev_ins + s; device inputs
        // use ids 1..=dev_ins, so they can be read straight from the callback's pointers.
        let mut slots = 1usize;
        let mut out_buf: Vec<Vec<usize>> = Vec::with_capacity(n);
        for nd in &g.nodes {
            let ids = if nd.kind == StepKind::AudioIn {
                (0..dev_ins).map(|k| 1 + k).collect()
            } else {
                (0..nd.outs)
                    .map(|_| {
                        let id = dev_ins + slots;
                        slots += 1;
                        id
                    })
                    .collect()
            };
            out_buf.push(ids);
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
                if pos_of[si] >= pos_of[i] {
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
                if list.len() >= 2 {
                    mix[ch] = dev_ins + slots;
                    slots += 1;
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
            let out_ids = out_buf[i].clone();
            steps.push(Step {
                cell: nd.cell.clone(),
                kind: nd.kind,
                sources,
                mix,
                in_ptrs: vec![std::ptr::null(); ins],
                out_ptrs: vec![std::ptr::null_mut(); out_ids.len()],
                outs: out_ids,
                gets_midi,
                midi_channel: nd.midi_channel,
                midi_from,
                osc_midi: nd.osc_midi,
                has_osc_midi: nd.has_osc_midi,
                midi_out: Vec::with_capacity(MIDI_OUT_CAP),
            });
        }
        let pool = vec![0.0f32; slots * max_block];
        // A processor output with one consumer, and that consumer the device output, renders
        // directly into the device buffer. Everything else stays in the pool and is copied.
        let mut uses = vec![0usize; dev_ins + slots];
        // The AudioOut step's sources mirror `dev_out` one channel at a time, so count them
        // once through `dev_out`; only non-output steps read pool buffers on their own.
        for st in &steps {
            if st.kind == StepKind::AudioOut {
                continue;
            }
            for list in &st.sources {
                for &id in list {
                    uses[id] += 1;
                }
            }
        }
        for (list, _) in &dev_out {
            for &id in list {
                uses[id] += 1;
            }
        }
        let mut redirect = vec![usize::MAX; slots];
        for (k, (list, _)) in dev_out.iter().enumerate() {
            if let [id] = list[..] {
                if let Some(slot) = id.checked_sub(dev_ins).filter(|&s| s != 0) {
                    if uses[id] == 1 && steps.iter().any(|s| s.kind == StepKind::Proc && s.outs.contains(&id)) {
                        redirect[slot] = k;
                    }
                }
            }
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
        let plan = Box::new(Plan {
            steps,
            pool,
            max_block,
            dev_channels: dev_ins,
            dev_in,
            dev_out,
            redirect,
            maps,
            osc,
            scratch: Vec::with_capacity(MIDI_CAP),
            midi_out: vec![MidiEvent::default(); MIDI_OUT_CAP],
        });
        // Keep the audio-thread buffers resident so a page fault can't miss a callback deadline.
        crate::engine::rt::lock_slice(&plan.pool);
        plan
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

    #[allow(clippy::too_many_arguments)]
    fn run(&mut self, frames: usize, t: &Transport, midi: &[MidiEvent], osc_midi: &[(u64, MidiEvent)], ext: ExtBuffers<'_>) {
        let mb = self.max_block;
        let dev_channels = self.dev_channels;
        let Plan { steps, scratch, midi_out, pool, redirect, .. } = self;
        let pool_base = pool.as_mut_ptr();
        let pool_const = pool_base as *const f32;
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
            let st = &mut steps[si];
            // Point this step's inputs straight at device inputs or pool buffers, summing any
            // channel with several cables into its mix buffer. Nothing is copied here.
            for ch_i in 0..st.sources.len() {
                let srcs = &st.sources[ch_i];
                st.in_ptrs[ch_i] = match srcs.len() {
                    0 => pool_const,
                    1 => buf_ptr(srcs[0], dev_channels, pool_const, mb, redirect, ext),
                    _ => {
                        let dst = unsafe { pool_base.add((st.mix[ch_i] - dev_channels) * mb) };
                        let d = unsafe { std::slice::from_raw_parts_mut(dst, frames) };
                        let first = unsafe { std::slice::from_raw_parts(buf_ptr(srcs[0], dev_channels, pool_const, mb, redirect, ext), frames) };
                        d.copy_from_slice(first);
                        for &s in &srcs[1..] {
                            let src = unsafe {
                                std::slice::from_raw_parts(buf_ptr(s, dev_channels, pool_const, mb, redirect, ext), frames)
                            };
                            d.iter_mut().zip(src).for_each(|(a, b)| *a += *b);
                        }
                        dst as *const f32
                    }
                };
            }
            if st.kind != StepKind::Proc {
                continue;
            }
            for (o, &id) in st.outs.iter().enumerate() {
                st.out_ptrs[o] = buf_ptr(id, dev_channels, pool_const, mb, redirect, ext) as *mut f32;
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
                let n = p.drain_midi(midi_out).min(MIDI_OUT_CAP);
                st.midi_out.extend_from_slice(&midi_out[..n]);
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
            tempo: if sh.tempo() > 0.0 { sh.tempo().clamp(1.0, 999.0) } else { 120.0 },
            sample_pos: sh.sample_pos.load(Ordering::Relaxed),
            sample_rate: self.sample_rate,
            num: 4,
            den: 4,
        };
        let mb = plan.max_block;
        let mut done = 0;
        while done < frames {
            let n = mb.min(frames - done);
            let midi: &[MidiEvent] = if done == 0 { &self.midi } else { &[] };
            let osc: &[(u64, MidiEvent)] = if done == 0 { &osc_packed[..n_osc] } else { &[] };
            let ext = ExtBuffers { ins, outs, done };
            plan.run(n, &t, midi, osc, ext);
            let dev_channels = plan.dev_channels;
            let pool_base = plan.pool.as_ptr();
            let redirect = plan.redirect.as_slice();
            for (k, &op) in outs.iter().enumerate() {
                if op.is_null() {
                    continue;
                }
                let d = std::slice::from_raw_parts_mut(op.add(done), n);
                match plan.dev_out.get(k) {
                    Some((srcs, mix)) if !srcs.is_empty() => {
                        let b = if srcs.len() == 1 { srcs[0] } else { *mix };
                        let src = buf_ptr(b, dev_channels, pool_base, mb, redirect, ext);
                        // A redirected last processor already rendered into this output buffer.
                        if src as *mut f32 == op.add(done) {
                            continue;
                        }
                        d.copy_from_slice(std::slice::from_raw_parts(src, n));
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
        AUDIO_THREAD.with(|c| c.set(false));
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
    /// Driver-preferred buffer when `low_latency_buffer` is true; used to back off on overload.
    pub preferred_block: u32,
    /// The buffer is smaller than the driver/Windows default to reduce latency.
    pub low_latency_buffer: bool,
    pub mixed: Option<Arc<bridge::Timing>>,
}

impl DeviceInfo {
    /// Driver-reported input plus output delay in samples. Audio passes through the host
    /// inside one callback, so the host adds no buffer between them.
    pub fn round_trip_samples(&self) -> u32 {
        self.in_latency.saturating_add(self.out_latency)
    }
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
    /// Newest plan that didn't fit in the lock-free handoff queue yet; flushed by the UI.
    pending_plan: Option<Box<Plan>>,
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
            pending_plan: None,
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

    #[mutants::skip]
    // Reads delay state from an open hardware device; the update arithmetic is tested in mixed.rs.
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

    #[mutants::skip]
    // Opens a native audio driver's control panel; needs a real driver window.
    pub fn control_panel(&self) {
        match &self.device {
            Some(Device::Asio(d)) => d.control_panel(),
            Some(Device::Mixed(d)) => d.asio.control_panel(),
            _ => {}
        }
    }

    #[mutants::skip]
    // Reads failure flags set by live driver callbacks; the mixed-route flag helper is tested.
    pub fn device_lost(&self) -> bool {
        match &self.device {
            Some(Device::Asio(_)) => asio::reset_requested(),
            Some(Device::Cpal(d)) => d.failed(),
            Some(Device::Mixed(d)) => mixed::lost_flag(asio::reset_requested(), &d.failed),
            None => false,
        }
    }

    pub fn set_plan(&mut self, plan: Box<Plan>) {
        if self.running {
            // While audio runs, the UI thread never takes the runtime lock: a busy UI frame
            // must not make the callback's try_lock fail and emit silence.
            match self.plan_tx.push(plan) {
                Ok(()) => {}
                Err(rtrb::PushError::Full(plan)) => self.pending_plan = Some(plan),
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
        if let Some(plan) = self.pending_plan.take() {
            if self.running {
                if let Err(rtrb::PushError::Full(plan)) = self.plan_tx.push(plan) {
                    self.pending_plan = Some(plan);
                }
            } else if let Ok(mut rt) = self.runtime.lock() {
                rt.take_new_plans();
                rt.plan = plan;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct Seen {
        calls: AtomicUsize,
        params: Mutex<Vec<(i32, f32)>>,
        midi: Mutex<Vec<MidiEvent>>,
    }

    impl Seen {
        fn last_param(&self, index: i32) -> Option<f32> {
            self.params.lock().unwrap().iter().rev().find(|(i, _)| *i == index).map(|(_, v)| *v)
        }
    }

    struct Probe {
        gain: f32,
        seen: Arc<Seen>,
        emit: Vec<MidiEvent>,
    }

    impl Processor for Probe {
        fn prepare(&mut self, _sample_rate: f64, _max_block: usize) {}

        fn process(&mut self, a: &ProcessArgs) {
            self.seen.calls.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut m) = self.seen.midi.lock() {
                m.extend_from_slice(a.midi_in);
            }
            for i in 0..a.outputs.len() {
                let d = a.output(i);
                if i < a.inputs.len() {
                    let s = a.input(i);
                    for (o, &x) in d.iter_mut().zip(s) {
                        *o = x * self.gain;
                    }
                } else {
                    d.fill(0.0);
                }
            }
        }

        fn set_parameter(&mut self, index: i32, value: f32) {
            self.seen.params.lock().unwrap().push((index, value));
        }

        fn drain_midi(&mut self, out: &mut [MidiEvent]) -> usize {
            let n = self.emit.len().min(out.len());
            out[..n].copy_from_slice(&self.emit[..n]);
            n
        }
    }

    fn nd(cell: Arc<NodeCell>, kind: StepKind, ins: usize, outs: usize) -> NodeDesc {
        NodeDesc { cell, kind, ins, outs, midi_channel: 0, osc_midi: 0, has_osc_midi: false }
    }

    fn probe_cell(id: u32, gain: f32, emit: Vec<MidiEvent>, seen: &Arc<Seen>) -> Arc<NodeCell> {
        NodeCell::new(id, Some(Box::new(Probe { gain, seen: seen.clone(), emit })))
    }

    fn render(engine: &Engine, inputs: &[Vec<f32>], outs: usize, frames: usize) -> Vec<Vec<f32>> {
        let mut out = vec![vec![0.0f32; frames]; outs];
        let ip: Vec<*const f32> = inputs.iter().map(|v| v.as_ptr()).collect();
        let op: Vec<*mut f32> = out.iter_mut().map(|v| v.as_mut_ptr()).collect();
        let mut rt = engine.runtime.lock().unwrap();
        unsafe { rt.process(&ip, &op, frames) };
        out
    }

    fn send_midi(engine: &Engine, events: &[[u8; 3]]) {
        let mut tx = engine.midi_tx.lock().unwrap();
        for b in events {
            tx.push(MidiEvent::new(b).unwrap()).unwrap();
        }
    }

    #[test]
    fn plan_processes_audio_in_order_bypasses_and_sums_inputs() {
        let mut engine = Engine::new();
        let seen1 = Arc::new(Seen::default());
        let seen2 = Arc::new(Seen::default());
        let cell1 = probe_cell(1, 3.0, Vec::new(), &seen1);
        let cell2 = probe_cell(2, 2.0, Vec::new(), &seen2);
        let audio_in = NodeCell::new(0, None);
        let audio_out = NodeCell::new(3, None);
        let mut g = GraphDesc::default();
        // Nodes are deliberately out of order to exercise the topological sort.
        g.nodes = vec![
            nd(audio_out.clone(), StepKind::AudioOut, 0, 0),
            nd(cell2.clone(), StepKind::Proc, 1, 1),
            nd(cell1.clone(), StepKind::Proc, 1, 1),
            nd(audio_in.clone(), StepKind::AudioIn, 0, 0),
        ];
        g.conns = vec![(0, 0, 1, 0), (1, 0, 2, 0), (2, 0, 3, 0)];
        engine.set_plan(Plan::build(&g, 16, 1, 1));

        // 40 frames over a 16-sample plan splits into 16 + 16 + 8.
        let out = render(&engine, &[vec![0.25; 40]], 1, 40);
        assert!(out[0].iter().all(|&v| (v - 1.5).abs() < 1e-6), "{:?}", &out[0][..4]);
        assert_eq!((seen1.calls.load(Ordering::Relaxed), seen2.calls.load(Ordering::Relaxed)), (3, 3));

        // A bypassed processor copies its input straight to its output.
        cell1.bypass.store(true, Ordering::Relaxed);
        let out = render(&engine, &[vec![0.25; 16]], 1, 16);
        assert!(out[0].iter().all(|&v| (v - 0.5).abs() < 1e-6));
        cell1.bypass.store(false, Ordering::Relaxed);

        // Two cables into one input are summed before the processor.
        let seen_a = Arc::new(Seen::default());
        let seen_b = Arc::new(Seen::default());
        let src_a = probe_cell(10, 1.0, Vec::new(), &seen_a);
        let src_b = probe_cell(11, 2.0, Vec::new(), &seen_b);
        let sum = probe_cell(12, 1.0, Vec::new(), &Arc::new(Seen::default()));
        let audio_out2 = NodeCell::new(13, None);
        let mut g2 = GraphDesc::default();
        g2.nodes = vec![
            nd(audio_in, StepKind::AudioIn, 0, 0),
            nd(src_a, StepKind::Proc, 1, 1),
            nd(src_b, StepKind::Proc, 1, 1),
            nd(sum, StepKind::Proc, 1, 1),
            nd(audio_out2, StepKind::AudioOut, 0, 0),
        ];
        g2.conns = vec![(0, 0, 10, 0), (0, 0, 11, 0), (10, 0, 12, 0), (11, 0, 12, 0), (12, 0, 13, 0)];
        engine.set_plan(Plan::build(&g2, 16, 1, 1));
        let out = render(&engine, &[vec![0.25; 8]], 1, 8);
        assert!(out[0].iter().all(|&v| (v - 0.75).abs() < 1e-6));
    }

    struct PtrProbe {
        gain: f32,
        seen: Arc<Mutex<Vec<(usize, usize)>>>,
    }

    impl Processor for PtrProbe {
        fn prepare(&mut self, _: f64, _: usize) {}
        fn process(&mut self, a: &ProcessArgs) {
            self.seen.lock().unwrap().push((a.inputs[0] as usize, a.outputs[0] as usize));
            let s = a.input(0);
            let d = a.output(0);
            for (o, x) in d.iter_mut().zip(s) {
                *o = *x * self.gain;
            }
        }
    }

    fn ptr_probe(id: u32, gain: f32, seen: &Arc<Mutex<Vec<(usize, usize)>>>) -> Arc<NodeCell> {
        NodeCell::new(id, Some(Box::new(PtrProbe { gain, seen: seen.clone() })))
    }

    #[test]
    fn device_io_and_the_last_processor_share_buffers_without_pool_copies() {
        let mut engine = Engine::new();
        let first_seen = Arc::new(Mutex::new(Vec::new()));
        let last_seen = Arc::new(Mutex::new(Vec::new()));
        let mut g = GraphDesc::default();
        g.nodes = vec![
            nd(NodeCell::new(1, None), StepKind::AudioIn, 0, 0),
            nd(ptr_probe(2, 2.0, &first_seen), StepKind::Proc, 1, 1),
            nd(ptr_probe(3, 3.0, &last_seen), StepKind::Proc, 1, 1),
            nd(NodeCell::new(4, None), StepKind::AudioOut, 0, 0),
        ];
        g.conns = vec![(1, 0, 2, 0), (2, 0, 3, 0), (3, 0, 4, 0)];
        engine.set_plan(Plan::build(&g, 16, 1, 1));
        let input = vec![0.25f32; 32];
        let mut output = vec![0.0f32; 32];
        let ip = [input.as_ptr()];
        let op = [output.as_mut_ptr()];
        {
            let mut rt = engine.runtime.lock().unwrap();
            unsafe { rt.process(&ip, &op, 32) };
        }
        let first = first_seen.lock().unwrap().clone();
        let last = last_seen.lock().unwrap().clone();
        assert!(!in_audio_thread(), "the audio-thread flag is cleared when the callback returns");
        assert_eq!((first.len(), last.len()), (2, 2));
        // The input feeds the first processor straight from the device's buffer.
        assert_eq!(first[0].0, input.as_ptr() as usize);
        assert_eq!(first[1].0, unsafe { input.as_ptr().add(16) } as usize);
        // The last processor renders straight into the device's output buffer.
        assert_eq!(last[0].1, output.as_ptr() as usize);
        assert_eq!(last[1].1, unsafe { output.as_ptr().add(16) } as usize);
        // Two processors in a chain still hand off through the pool between them.
        assert_eq!(last[0].0, first[0].1);
        assert_ne!(first[0].1, output.as_ptr() as usize);
        assert!(output.iter().all(|&v| (v - 1.5).abs() < 1e-6), "{output:?}");
    }

    #[test]
    fn a_feedback_loop_does_not_hang_or_recurse() {
        let mut engine = Engine::new();
        let seen1 = Arc::new(Seen::default());
        let seen2 = Arc::new(Seen::default());
        let c1 = probe_cell(1, 2.0, Vec::new(), &seen1);
        let c2 = probe_cell(2, 3.0, Vec::new(), &seen2);
        let audio_in = NodeCell::new(0, None);
        let audio_out = NodeCell::new(3, None);
        let mut g = GraphDesc::default();
        g.nodes = vec![
            nd(audio_in, StepKind::AudioIn, 0, 0),
            nd(c1, StepKind::Proc, 1, 1),
            nd(c2, StepKind::Proc, 1, 1),
            nd(audio_out, StepKind::AudioOut, 0, 0),
        ];
        g.conns = vec![(0, 0, 1, 0), (1, 0, 2, 0), (2, 0, 3, 0), (2, 0, 1, 0)];
        engine.set_plan(Plan::build(&g, 16, 1, 1));
        let out = render(&engine, &[vec![0.25; 8]], 1, 8);
        assert!(out[0].iter().all(|&v| v.is_finite()));
        assert_eq!((seen1.calls.load(Ordering::Relaxed), seen2.calls.load(Ordering::Relaxed)), (0, 0));
    }

    fn build_midi_route(a_chan: u8, b_chan: u8) -> (GraphDesc, Arc<Seen>, Arc<Seen>) {
        let seen_a = Arc::new(Seen::default());
        let seen_b = Arc::new(Seen::default());
        let a = probe_cell(2, 1.0, vec![MidiEvent::new(&[0x92, 60, 100]).unwrap()], &seen_a);
        let b = probe_cell(3, 1.0, Vec::new(), &seen_b);
        let mut na = nd(a, StepKind::Proc, 0, 0);
        na.midi_channel = a_chan;
        let mut nb = nd(b, StepKind::Proc, 0, 0);
        nb.midi_channel = b_chan;
        let mut g = GraphDesc::default();
        g.nodes = vec![nd(NodeCell::new(1, None), StepKind::MidiIn, 0, 0), na, nb];
        g.conns = vec![(1, MIDI_PIN, 2, MIDI_PIN), (2, MIDI_PIN, 3, MIDI_PIN)];
        (g, seen_a, seen_b)
    }

    #[test]
    fn midi_routes_from_the_input_through_plugins_with_channel_filters() {
        let mut engine = Engine::new();
        let (g, seen_a, seen_b) = build_midi_route(2, 0);
        engine.set_plan(Plan::build(&g, 16, 0, 0));
        send_midi(&engine, &[[0x92, 62, 52], [0x91, 60, 50], [0xF8, 0, 0]]);
        render(&engine, &[], 0, 8);
        let got_a: Vec<u8> = seen_a.midi.lock().unwrap().iter().map(|e| e.data[1]).collect();
        assert_eq!(got_a, vec![60], "only matching-channel notes and no system messages pass a channel filter");
        let got_b: Vec<[u8; 3]> = seen_b.midi.lock().unwrap().iter().map(|e| e.data).collect();
        assert_eq!(got_b, vec![[0x92, 60, 100]], "a plugin's forwarded output reaches the next plugin on Omni");

        // A later plugin on a different channel drops the forwarded note.
        let (g4, _a4, b4) = build_midi_route(2, 4);
        engine.set_plan(Plan::build(&g4, 16, 0, 0));
        send_midi(&engine, &[[0x91, 60, 50]]);
        render(&engine, &[], 0, 8);
        assert!(b4.midi.lock().unwrap().is_empty());
    }

    #[test]
    fn midi_cc_maps_to_parameter_ranges_latches_and_bypass() {
        let mut engine = Engine::new();
        let seen = Arc::new(Seen::default());
        let cell = probe_cell(2, 1.0, Vec::new(), &seen);
        let mut g = GraphDesc::default();
        g.nodes = vec![nd(NodeCell::new(1, None), StepKind::MidiIn, 0, 0), nd(cell.clone(), StepKind::Proc, 0, 0)];
        g.conns = vec![(1, MIDI_PIN, 2, MIDI_PIN)];
        g.midi_maps = vec![
            MidiMap { node: 2, param: 5, cc: 7, channel: 1, latch: false, lower: 0.2, upper: 0.8 },
            MidiMap { node: 2, param: 3, cc: 20, channel: 1, latch: true, lower: 0.25, upper: 0.75 },
            MidiMap { node: 2, param: -1, cc: 64, channel: 0, latch: true, lower: 0.0, upper: 1.0 },
            MidiMap { node: 999, param: 1, cc: 1, channel: 0, latch: false, lower: 0.0, upper: 1.0 },
        ];
        engine.set_plan(Plan::build(&g, 16, 0, 0));

        send_midi(&engine, &[[0xB0, 7, 127]]);
        render(&engine, &[], 0, 8);
        assert_eq!(seen.last_param(5), Some(0.8));
        // Noon on another channel or another controller leaves it alone.
        send_midi(&engine, &[[0xB1, 7, 0], [0xB1, 7, 127], [0xB0, 8, 0]]);
        render(&engine, &[], 0, 8);
        assert_eq!(seen.last_param(5), Some(0.8));
        send_midi(&engine, &[[0xB0, 7, 64]]);
        render(&engine, &[], 0, 8);
        let expected = 0.2 + 0.6 * 64.0 / 127.0;
        assert!((seen.last_param(5).unwrap() - expected).abs() < 1e-5);

        // Latch toggles on non-zero values and ignores zero.
        send_midi(&engine, &[[0xB0, 20, 127]]);
        render(&engine, &[], 0, 8);
        assert_eq!(seen.last_param(3), Some(0.75));
        send_midi(&engine, &[[0xB0, 20, 0]]);
        render(&engine, &[], 0, 8);
        assert_eq!(seen.last_param(3), Some(0.75));
        send_midi(&engine, &[[0xB0, 20, 64]]);
        render(&engine, &[], 0, 8);
        assert_eq!(seen.last_param(3), Some(0.25));

        // Mapping parameter -1 drives the bypass flag.
        send_midi(&engine, &[[0xB5, 64, 127]]);
        render(&engine, &[], 0, 8);
        assert!(cell.bypass.load(Ordering::Relaxed));
        send_midi(&engine, &[[0xB5, 64, 0]]);
        render(&engine, &[], 0, 8);
        assert!(cell.bypass.load(Ordering::Relaxed));
        send_midi(&engine, &[[0xB5, 64, 1]]);
        render(&engine, &[], 0, 8);
        assert!(!cell.bypass.load(Ordering::Relaxed));
    }

    #[test]
    fn osc_floats_choose_their_index_and_osc_midi_reaches_the_node() {
        let mut engine = Engine::new();
        let seen = Arc::new(Seen::default());
        let cell = probe_cell(2, 1.0, Vec::new(), &seen);
        let mut node = nd(cell, StepKind::Proc, 0, 0);
        node.has_osc_midi = true;
        node.osc_midi = osc_hash("/midi");
        node.midi_channel = 2;
        let mut g = GraphDesc::default();
        g.nodes = vec![node];
        g.osc_maps = vec![OscMap { node: 2, param: 4, index: 1, address: "/gain".into() }];
        engine.set_plan(Plan::build(&g, 16, 0, 0));
        {
            let mut tx = engine.osc_tx.lock().unwrap();
            tx.push(OscEvent::float(osc_hash("/gain"), 1, 0.75)).unwrap();
            tx.push(OscEvent::float(osc_hash("/gain"), 0, 0.1)).unwrap();
            tx.push(OscEvent::float(osc_hash("/other"), 1, 0.1)).unwrap();
            tx.push(OscEvent::midi(osc_hash("/midi"), [0x92, 62, 110])).unwrap();
            tx.push(OscEvent::midi(osc_hash("/midi"), [0x91, 60, 100])).unwrap();
        }
        render(&engine, &[], 0, 8);
        assert_eq!(seen.last_param(4), Some(0.75));
        let notes: Vec<(u8, u8)> = seen.midi.lock().unwrap().iter().map(|e| (e.data[0], e.data[1])).collect();
        assert_eq!(notes, vec![(0x91, 60)]);
    }

    #[test]
    fn transport_callbacks_cpu_and_test_tone_follow_the_shared_state() {
        let mut engine = Engine::new();
        assert_eq!((engine.sample_rate(), engine.block(), engine.active_ins(), engine.active_outs()), (44100.0, 512, 2, 2));
        assert_eq!(engine.cpu(), 0.0);
        assert!(engine.mixed_delay().is_none());
        assert!(!engine.device_lost());
        assert!(engine.start().is_err());
        assert!(!engine.running);
        engine.shared.set_tempo(137.5);
        assert_eq!(engine.shared.tempo(), 137.5);
        engine.shared.playing.store(true, Ordering::Relaxed);
        engine.shared.sample_pos.store(100, Ordering::Relaxed);
        render(&engine, &[], 1, 16);
        assert_eq!(engine.shared.sample_pos.load(Ordering::Relaxed), 116);
        assert_eq!(engine.shared.callbacks.load(Ordering::Relaxed), 1);
        assert!(engine.cpu().is_finite() && engine.cpu() >= 0.0);
        engine.shared.rtz.store(true, Ordering::Relaxed);
        render(&engine, &[], 1, 16);
        assert_eq!(engine.shared.sample_pos.load(Ordering::Relaxed), 16);
        assert!(!engine.shared.rtz.load(Ordering::Relaxed));

        // A test tone fills the requested half-second countdown on every output, then stops.
        engine.shared.playing.store(false, Ordering::Relaxed);
        engine.play_test_tone();
        let expected = (engine.sample_rate() * 0.5) as u32;
        assert_eq!(engine.shared.tone_left.load(Ordering::Relaxed), expected.max(1));
        let out = render(&engine, &[], 2, 32);
        assert_eq!(engine.shared.tone_left.load(Ordering::Relaxed), expected - 32);
        assert!(out[0].iter().any(|&v| v.abs() > 0.05));
        assert_eq!(out[0], out[1]);
        engine.shared.tone_left.store(4, Ordering::Relaxed);
        let out = render(&engine, &[], 1, 16);
        assert_eq!(engine.shared.tone_left.load(Ordering::Relaxed), 0);
        assert!(out[0][..4].iter().any(|&v| v != 0.0));
        assert!(out[0][4..].iter().all(|&v| v == 0.0));
        assert!(out[0].iter().all(|v| v.abs() <= 0.2));
    }

    #[test]
    fn a_new_plan_handed_over_while_running_replaces_the_old_one_on_the_next_callback() {
        let make_plan = |gain: f32| {
            let seen = Arc::new(Seen::default());
            let cell = probe_cell(2, gain, Vec::new(), &seen);
            let mut g = GraphDesc::default();
            g.nodes = vec![
                nd(NodeCell::new(0, None), StepKind::AudioIn, 0, 0),
                nd(cell, StepKind::Proc, 1, 1),
                nd(NodeCell::new(3, None), StepKind::AudioOut, 0, 0),
            ];
            g.conns = vec![(0, 0, 2, 0), (2, 0, 3, 0)];
            (Plan::build(&g, 16, 1, 1), seen)
        };
        let mut engine = Engine::new();
        engine.running = true;
        let (p1, _) = make_plan(2.0);
        let (p2, _) = make_plan(3.0);
        engine.set_plan(p1);
        engine.set_plan(p2);
        // While running, plans wait in the lock-free queue until the audio callback takes them.
        let out = render(&engine, &[vec![0.25; 8]], 1, 8);
        assert!(out[0].iter().all(|&v| (v - 0.75).abs() < 1e-6));
        engine.running = false;
        engine.collect_garbage();
        engine.stop();
        assert!(!engine.running);
        assert_eq!(engine.shared.cpu.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_full_plan_queue_retains_the_newest_plan_for_the_ui_to_flush() {
        let make = |gain: f32| {
            let seen = Arc::new(Seen::default());
            let cell = probe_cell(2, gain, Vec::new(), &seen);
            let mut g = GraphDesc::default();
            g.nodes = vec![
                nd(NodeCell::new(0, None), StepKind::AudioIn, 0, 0),
                nd(cell, StepKind::Proc, 1, 1),
                nd(NodeCell::new(3, None), StepKind::AudioOut, 0, 0),
            ];
            g.conns = vec![(0, 0, 2, 0), (2, 0, 3, 0)];
            (Plan::build(&g, 16, 1, 1), seen)
        };
        let mut engine = Engine::new();
        engine.running = true;
        for _ in 0..32 {
            let (p, _) = make(1.0);
            engine.set_plan(p);
        }
        let (p, seen) = make(5.0);
        engine.set_plan(p);
        assert!(engine.pending_plan.is_some(), "the 33rd plan should wait for queue space");
        let out = render(&engine, &[vec![0.5; 8]], 1, 8);
        assert!(out[0].iter().all(|&v| (v - 0.5).abs() < 1e-6), "queued plan ran");
        engine.collect_garbage();
        assert!(engine.pending_plan.is_none(), "the pending plan moved into the queue");
        let out = render(&engine, &[vec![0.5; 8]], 1, 8);
        assert!(out[0].iter().all(|&v| (v - 2.5).abs() < 1e-6), "latest plan ran");
        assert!(seen.calls.load(Ordering::Relaxed) > 0);
    }

    struct QuietProc {
        gain: f32,
        midi_seen: Arc<AtomicUsize>,
    }

    impl Processor for QuietProc {
        fn prepare(&mut self, _sample_rate: f64, _max_block: usize) {}

        fn process(&mut self, a: &ProcessArgs) {
            self.midi_seen.fetch_add(a.midi_in.len(), Ordering::Relaxed);
            for i in 0..a.outputs.len() {
                let d = a.output(i);
                if i < a.inputs.len() {
                    let s = a.input(i);
                    d.iter_mut().zip(s).for_each(|(o, x)| *o = *x * self.gain);
                } else {
                    d.fill(0.0);
                }
            }
        }

        fn set_parameter(&mut self, index: i32, value: f32) {
            if index == 0 {
                self.gain = value;
            }
        }

        fn drain_midi(&mut self, out: &mut [MidiEvent]) -> usize {
            if let Some(first) = out.first_mut() {
                *first = MidiEvent { frame: 0, len: 3, data: [0x90, 60, 100] };
                1
            } else {
                0
            }
        }
    }

    #[test]
    fn the_audio_callback_path_never_allocates_even_with_midi_and_osc_traffic() {
        let midi1 = Arc::new(AtomicUsize::new(0));
        let midi2 = Arc::new(AtomicUsize::new(0));
        let p1 = NodeCell::new(1, Some(Box::new(QuietProc { gain: 1.0, midi_seen: midi1.clone() })));
        let p2 = NodeCell::new(2, Some(Box::new(QuietProc { gain: 1.0, midi_seen: midi2.clone() })));
        let mut n1 = nd(p1, StepKind::Proc, 1, 1);
        n1.has_osc_midi = true;
        n1.osc_midi = osc_hash("/midi");
        let n2 = nd(p2, StepKind::Proc, 1, 1);
        let mut g = GraphDesc::default();
        g.nodes = vec![
            nd(NodeCell::new(0, None), StepKind::AudioIn, 0, 0),
            n1,
            n2,
            nd(NodeCell::new(3, None), StepKind::AudioOut, 0, 0),
            nd(NodeCell::new(4, None), StepKind::MidiIn, 0, 0),
        ];
        g.conns = vec![(0, 0, 1, 0), (1, 0, 2, 0), (2, 0, 3, 0), (4, MIDI_PIN, 1, MIDI_PIN), (1, MIDI_PIN, 2, MIDI_PIN)];
        g.midi_maps = vec![MidiMap { node: 1, param: 0, cc: 7, channel: 0, latch: false, lower: 0.0, upper: 1.0 }];
        g.osc_maps = vec![OscMap { node: 1, param: 0, index: 0, address: "/gain".into() }];
        let mut engine = Engine::new();
        engine.set_plan(Plan::build(&g, 16, 1, 1));
        // Fill the queues before measuring: these pushes happen on the window thread.
        send_midi(&engine, &[[0xB0, 7, 64], [0x90, 60, 100]]);
        {
            let mut tx = engine.osc_tx.lock().unwrap();
            tx.push(OscEvent::float(osc_hash("/gain"), 0, 0.5)).unwrap();
            tx.push(OscEvent::midi(osc_hash("/midi"), [0x90, 62, 100])).unwrap();
        }
        let input = vec![vec![0.25f32; 64]];
        let mut output = vec![vec![0.0f32; 64]];
        let ip: Vec<*const f32> = input.iter().map(|v| v.as_ptr()).collect();
        let op: Vec<*mut f32> = output.iter_mut().map(|v| v.as_mut_ptr()).collect();
        let mut rt = engine.runtime.lock().unwrap();
        let (_, allocations) = crate::alloc_probe::count_allocations(|| unsafe { rt.process(&ip, &op, 64) });
        assert_eq!(allocations, 0, "the audio callback allocated on its hot path");
        assert!(output[0].iter().all(|&v| (v - 0.125).abs() < 1e-6));
        assert!(midi2.load(Ordering::Relaxed) > 0, "MIDI did not pass from one processor to the next");
    }

    #[test]
    fn device_latency_round_trip_adds_no_extra_host_buffer() {
        let info = DeviceInfo { in_latency: 128, out_latency: 256, block: 512, ..Default::default() };
        assert_eq!(info.round_trip_samples(), 384);
        assert_eq!(DeviceInfo::default().round_trip_samples(), 0);
        assert_eq!(DeviceInfo { in_latency: u32::MAX, out_latency: 1, ..Default::default() }.round_trip_samples(), u32::MAX);
    }

    #[test]
    fn midi_events_channels_transport_and_osc_hashes_follow_the_contract() {
        assert!(MidiEvent::new(&[]).is_none());
        assert!(MidiEvent::new(&[0x90, 60, 100, 1]).is_none());
        assert!(MidiEvent::new(&[60, 100]).is_none());
        let ev = MidiEvent::new(&[0x92, 60, 100]).unwrap();
        assert_eq!((ev.len, ev.data, ev.status(), ev.channel()), (3, [0x92, 60, 100], 0x90, 3));
        let two = MidiEvent::new(&[0x81, 61]).unwrap();
        assert_eq!((two.len, two.data), (2, [0x81, 61, 0]));
        let sys = MidiEvent::new(&[0xF8]).unwrap();
        assert_eq!((sys.status(), sys.channel()), (0xF0, 0));
        assert!(allows_channel(0, &sys));
        assert!(!allows_channel(1, &sys));
        let on = MidiEvent::new(&[0xB0, 7, 127]).unwrap();
        assert!(allows_channel(0, &on) && allows_channel(1, &on));
        assert!(!allows_channel(2, &on));
        assert_eq!(MidiEvent::new(&[0xAF, 1, 2]).unwrap().channel(), 16);
        let t = Transport { playing: true, tempo: 120.0, sample_pos: 48000, sample_rate: 48000.0, num: 4, den: 4 };
        assert!((t.ppq() - 2.0).abs() < 1e-12);
        let t = Transport { sample_pos: 24000, sample_rate: 44100.0, tempo: 90.0, ..t };
        assert!((t.ppq() - (24000.0 / 44100.0 * 90.0 / 60.0)).abs() < 1e-12);
        assert_eq!(osc_hash("abc"), 0xe71fa2190541574b);
        assert_ne!(osc_hash("/gain"), osc_hash("/gain2"));
        let f = OscEvent::float(7, 2, 0.5);
        assert_eq!((f.hash, f.index, f.kind, f.value, f.midi), (7, 2, OSC_FLOAT, 0.5, [0; 3]));
        let m = OscEvent::midi(9, [0x90, 60, 100]);
        assert_eq!((m.hash, m.index, m.kind, m.value, m.midi), (9, 0, OSC_MIDI, 0.0, [0x90, 60, 100]));
    }

    struct ThreadProbe {
        seen: Arc<Mutex<Vec<bool>>>,
    }

    impl Processor for ThreadProbe {
        fn prepare(&mut self, _sample_rate: f64, _max_block: usize) {}
        fn process(&mut self, a: &ProcessArgs) {
            self.seen.lock().unwrap().push(in_audio_thread());
            for i in 0..a.outputs.len() {
                a.output(i).fill(0.0);
            }
        }
    }

    #[test]
    fn in_audio_thread_is_true_only_while_a_callback_processes() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let cell = NodeCell::new(1, Some(Box::new(ThreadProbe { seen: seen.clone() })));
        let mut g = GraphDesc::default();
        g.nodes = vec![
            nd(NodeCell::new(0, None), StepKind::AudioIn, 0, 0),
            nd(cell, StepKind::Proc, 1, 1),
            nd(NodeCell::new(2, None), StepKind::AudioOut, 0, 0),
        ];
        g.conns = vec![(0, 0, 1, 0), (1, 0, 2, 0)];
        let mut engine = Engine::new();
        engine.set_plan(Plan::build(&g, 8, 1, 1));
        assert!(!in_audio_thread());
        let _ = render(&engine, &[vec![0.0; 4]], 1, 4);
        assert_eq!(*seen.lock().unwrap(), vec![true]);
        assert!(!in_audio_thread(), "the flag clears when the callback returns");
    }

    struct BareProc;

    impl Processor for BareProc {
        fn prepare(&mut self, _sample_rate: f64, _max_block: usize) {}
        fn process(&mut self, _a: &ProcessArgs) {}
    }

    #[test]
    fn processors_that_emit_no_midi_report_zero_events() {
        let mut out = [MidiEvent::default(); 4];
        assert_eq!(BareProc.drain_midi(&mut out), 0);
    }

    struct ConstProc(f32);

    impl Processor for ConstProc {
        fn prepare(&mut self, _sample_rate: f64, _max_block: usize) {}
        fn process(&mut self, a: &ProcessArgs) {
            for i in 0..a.outputs.len() {
                a.output(i).fill(self.0);
            }
        }
    }

    #[test]
    fn buf_ptr_resolves_silence_inputs_outputs_and_pool_slots() {
        let pool = vec![0.0f32; 8 * 8];
        let ins_data = [vec![1.0f32; 8], vec![2.0f32; 8]];
        let mut outs_data = [vec![3.0f32; 8], vec![4.0f32; 8]];
        let ins: Vec<*const f32> = ins_data.iter().map(|v| v.as_ptr()).collect();
        let outs: Vec<*mut f32> = outs_data.iter_mut().map(|v| v.as_mut_ptr()).collect();
        let ext = ExtBuffers { ins: &ins, outs: &outs, done: 2 };
        let pool_ptr = pool.as_ptr();

        assert_eq!(buf_ptr(0, 2, pool_ptr, 8, &[], ext), pool_ptr);
        assert_eq!(buf_ptr(1, 2, pool_ptr, 8, &[], ext), unsafe { ins_data[0].as_ptr().add(2) });
        assert_eq!(buf_ptr(2, 2, pool_ptr, 8, &[], ext), unsafe { ins_data[1].as_ptr().add(2) });

        let missing: [*const f32; 0] = [];
        let ext_missing = ExtBuffers { ins: &missing, outs: &outs, done: 2 };
        assert_eq!(buf_ptr(1, 2, pool_ptr, 8, &[], ext_missing), pool_ptr);
        let null_in = [std::ptr::null::<f32>()];
        let ext_null_in = ExtBuffers { ins: &null_in, outs: &outs, done: 2 };
        assert_eq!(buf_ptr(1, 2, pool_ptr, 8, &[], ext_null_in), pool_ptr);

        assert_eq!(buf_ptr(5, 2, pool_ptr, 8, &[], ext), unsafe { pool_ptr.add(3 * 8) });
        assert_eq!(buf_ptr(2, 0, pool_ptr, 8, &[], ext), unsafe { pool_ptr.add(2 * 8) });

        let redirect = [usize::MAX, 1, 0, usize::MAX];
        assert_eq!(buf_ptr(3, 2, pool_ptr, 8, &redirect, ext), unsafe { outs_data[1].as_ptr().add(2) });
        assert_eq!(buf_ptr(4, 2, pool_ptr, 8, &redirect, ext), unsafe { outs_data[0].as_ptr().add(2) });
        assert_eq!(buf_ptr(5, 2, pool_ptr, 8, &redirect, ext), unsafe { pool_ptr.add(3 * 8) });

        let redirect_missing = [usize::MAX, 3];
        assert_eq!(buf_ptr(3, 2, pool_ptr, 8, &redirect_missing, ext), unsafe { pool_ptr.add(1 * 8) });
        let redirect_null = [usize::MAX, 0];
        let null_out = [std::ptr::null_mut::<f32>()];
        let ext_null_out = ExtBuffers { ins: &ins, outs: &null_out, done: 2 };
        assert_eq!(buf_ptr(3, 2, pool_ptr, 8, &redirect_null, ext_null_out), unsafe { pool_ptr.add(1 * 8) });
    }

    #[test]
    fn audio_inputs_and_outputs_keep_channels_separate() {
        let mut engine = Engine::new();
        let seen = Arc::new(Seen::default());
        let cell = probe_cell(1, 2.0, Vec::new(), &seen);
        let mut g = GraphDesc::default();
        g.nodes = vec![
            nd(NodeCell::new(0, None), StepKind::AudioIn, 0, 0),
            nd(cell, StepKind::Proc, 2, 2),
            nd(NodeCell::new(2, None), StepKind::AudioOut, 0, 0),
        ];
        g.conns = vec![(0, 0, 1, 0), (0, 1, 1, 1), (1, 0, 2, 0), (1, 1, 2, 1)];
        engine.set_plan(Plan::build(&g, 16, 2, 2));
        let frames = 8;
        let out = render(&engine, &[vec![0.125; frames], vec![0.25; frames]], 2, frames);
        assert!(out[0].iter().all(|&v| (v - 0.25).abs() < 1e-6));
        assert!(out[1].iter().all(|&v| (v - 0.5).abs() < 1e-6));
    }

    #[test]
    fn parallel_processors_get_distinct_output_buffers() {
        let mut engine = Engine::new();
        let a = probe_cell(1, 2.0, Vec::new(), &Arc::new(Seen::default()));
        let b = probe_cell(2, 3.0, Vec::new(), &Arc::new(Seen::default()));
        let mut g = GraphDesc::default();
        g.nodes = vec![
            nd(NodeCell::new(0, None), StepKind::AudioIn, 0, 0),
            nd(a, StepKind::Proc, 1, 1),
            nd(b, StepKind::Proc, 1, 1),
            nd(NodeCell::new(3, None), StepKind::AudioOut, 0, 0),
        ];
        g.conns = vec![(0, 0, 1, 0), (0, 0, 2, 0), (1, 0, 3, 0), (2, 0, 3, 1)];
        engine.set_plan(Plan::build(&g, 16, 1, 2));
        let out = render(&engine, &[vec![0.25; 8]], 2, 8);
        assert!(out[0].iter().all(|&v| (v - 0.5).abs() < 1e-6), "{:?}", out[0]);
        assert!(out[1].iter().all(|&v| (v - 0.75).abs() < 1e-6), "{:?}", out[1]);
    }

    #[test]
    fn mixing_uses_private_scratch_space_when_the_sum_node_comes_first() {
        let mut engine = Engine::new();
        let sum = probe_cell(12, 1.0, Vec::new(), &Arc::new(Seen::default()));
        let a = probe_cell(10, 1.0, Vec::new(), &Arc::new(Seen::default()));
        let b = probe_cell(11, 2.0, Vec::new(), &Arc::new(Seen::default()));
        let mut g = GraphDesc::default();
        g.nodes = vec![
            nd(NodeCell::new(0, None), StepKind::AudioIn, 0, 0),
            nd(sum, StepKind::Proc, 1, 1),
            nd(a, StepKind::Proc, 1, 1),
            nd(b, StepKind::Proc, 1, 1),
            nd(NodeCell::new(13, None), StepKind::AudioOut, 0, 0),
        ];
        g.conns = vec![(0, 0, 10, 0), (0, 0, 11, 0), (10, 0, 12, 0), (11, 0, 12, 0), (12, 0, 13, 0)];
        engine.set_plan(Plan::build(&g, 16, 1, 1));
        let out = render(&engine, &[vec![0.25; 8]], 1, 8);
        assert!(out[0].iter().all(|&v| (v - 0.75).abs() < 1e-6), "{:?}", out[0]);
    }

    #[test]
    fn a_fanout_buffer_feeding_a_processor_and_an_output_stays_in_the_pool() {
        let mut engine = Engine::new();
        let a_seen = Arc::new(Mutex::new(Vec::new()));
        let b_seen = Arc::new(Mutex::new(Vec::new()));
        let mut g = GraphDesc::default();
        g.nodes = vec![
            nd(NodeCell::new(0, None), StepKind::AudioIn, 0, 0),
            nd(ptr_probe(1, 2.0, &a_seen), StepKind::Proc, 1, 1),
            nd(ptr_probe(2, 3.0, &b_seen), StepKind::Proc, 1, 1),
            nd(NodeCell::new(3, None), StepKind::AudioOut, 0, 0),
        ];
        g.conns = vec![(0, 0, 1, 0), (1, 0, 2, 0), (1, 0, 3, 0), (2, 0, 3, 1)];
        engine.set_plan(Plan::build(&g, 16, 1, 2));
        let input = vec![0.25f32; 8];
        let mut out = vec![vec![0.0f32; 8]; 2];
        let ip = [input.as_ptr()];
        let op: Vec<*mut f32> = out.iter_mut().map(|v| v.as_mut_ptr()).collect();
        {
            let mut rt = engine.runtime.lock().unwrap();
            unsafe { rt.process(&ip, &op, 8) };
        }
        let a = a_seen.lock().unwrap().clone();
        let b = b_seen.lock().unwrap().clone();
        assert!(out[0].iter().all(|&v| (v - 0.5).abs() < 1e-6));
        assert!(out[1].iter().all(|&v| (v - 1.5).abs() < 1e-6));
        // The fanout keeps A in the pool; only B's sole output is redirected to the device.
        assert_eq!(b[0].0, a[0].1, "B reads A's pool buffer");
        assert_ne!(a[0].1, out[0].as_ptr() as usize, "A must not render straight into the device output");
        assert_ne!(b[0].0, out[0].as_ptr() as usize);
        assert_eq!(b[0].1, unsafe { out[1].as_ptr().add(0) } as usize);
    }

    #[test]
    fn a_non_processor_source_buffer_is_not_redirected_into_an_output() {
        let mut g = GraphDesc::default();
        let midi = NodeDesc { cell: NodeCell::new(1, None), kind: StepKind::MidiIn, ins: 0, outs: 1, midi_channel: 0, osc_midi: 0, has_osc_midi: false };
        g.nodes = vec![midi, nd(NodeCell::new(2, None), StepKind::AudioOut, 0, 0)];
        g.conns = vec![(1, 0, 2, 0)];
        let mut engine = Engine::new();
        engine.set_plan(Plan::build(&g, 8, 0, 1));
        let mut out = vec![vec![1.0f32; 8]];
        let op = [out[0].as_mut_ptr()];
        {
            let mut rt = engine.runtime.lock().unwrap();
            unsafe { rt.process(&[], &op, 8) };
        }
        assert!(out[0].iter().all(|&v| v == 0.0), "an unwritten source copy must overwrite the output with silence");
    }

    #[test]
    fn a_self_connection_is_ignored_and_never_feeds_back_between_callbacks() {
        let mut engine = Engine::new();
        let seen = Arc::new(Seen::default());
        let cell = probe_cell(1, 2.0, Vec::new(), &seen);
        let mut g = GraphDesc::default();
        g.nodes = vec![
            nd(NodeCell::new(0, None), StepKind::AudioIn, 0, 0),
            nd(cell, StepKind::Proc, 1, 1),
            nd(NodeCell::new(2, None), StepKind::AudioOut, 0, 0),
        ];
        g.conns = vec![(0, 0, 1, 0), (1, 0, 1, 0), (1, 0, 2, 0)];
        engine.set_plan(Plan::build(&g, 16, 1, 1));
        for _ in 0..2 {
            let out = render(&engine, &[vec![0.25; 8]], 1, 8);
            assert!(out[0].iter().all(|&v| (v - 0.5).abs() < 1e-6), "{:?}", out[0]);
        }
    }

    #[test]
    fn processors_with_no_connected_inputs_emit_sound_and_idle_outputs_are_silenced() {
        let cell = NodeCell::new(1, Some(Box::new(ConstProc(0.5))));
        let mut g = GraphDesc::default();
        g.nodes = vec![
            nd(cell, StepKind::Proc, 1, 1),
            nd(NodeCell::new(2, None), StepKind::AudioOut, 0, 0),
        ];
        g.conns = vec![(1, 0, 2, 0)];
        let mut engine = Engine::new();
        engine.set_plan(Plan::build(&g, 8, 0, 2));
        let mut out = vec![vec![1.0f32; 8], vec![1.0f32; 8]];
        let op: Vec<*mut f32> = out.iter_mut().map(|v| v.as_mut_ptr()).collect();
        {
            let mut rt = engine.runtime.lock().unwrap();
            unsafe { rt.process(&[], &op, 8) };
        }
        assert!(out[0].iter().all(|&v| v == 0.5));
        assert!(out[1].iter().all(|&v| v == 0.0), "a disconnected output channel must not keep stale samples");
    }

    #[test]
    fn missing_device_input_pointers_are_treated_as_silence() {
        let mut engine = Engine::new();
        let seen = Arc::new(Seen::default());
        let cell = probe_cell(1, 2.0, Vec::new(), &seen);
        let mut g = GraphDesc::default();
        g.nodes = vec![
            nd(NodeCell::new(0, None), StepKind::AudioIn, 0, 0),
            nd(cell, StepKind::Proc, 1, 1),
            nd(NodeCell::new(2, None), StepKind::AudioOut, 0, 0),
        ];
        g.conns = vec![(0, 0, 1, 0), (1, 0, 2, 0)];
        engine.set_plan(Plan::build(&g, 8, 1, 1));
        let mut out = vec![vec![1.0f32; 8]];
        let ips = [std::ptr::null::<f32>()];
        let op = [out[0].as_mut_ptr()];
        {
            let mut rt = engine.runtime.lock().unwrap();
            unsafe { rt.process(&ips, &op, 8) };
        }
        assert!(out[0].iter().all(|&v| v == 0.0));
    }

    #[test]
    fn midi_status_and_channel_filters_match_the_mapping_contract() {
        let mut engine = Engine::new();
        let seen = Arc::new(Seen::default());
        let cell = probe_cell(2, 1.0, Vec::new(), &seen);
        let mut g = GraphDesc::default();
        g.nodes = vec![nd(NodeCell::new(1, None), StepKind::MidiIn, 0, 0), nd(cell, StepKind::Proc, 0, 0)];
        g.conns = vec![(1, MIDI_PIN, 2, MIDI_PIN)];
        g.midi_maps = vec![
            MidiMap { node: 2, param: 5, cc: 7, channel: 0, latch: false, lower: 0.0, upper: 1.0 },
            MidiMap { node: 2, param: 6, cc: 20, channel: 2, latch: false, lower: 0.0, upper: 1.0 },
            MidiMap { node: 2, param: 8, cc: 60, channel: 0, latch: false, lower: 0.0, upper: 1.0 },
        ];
        engine.set_plan(Plan::build(&g, 16, 0, 0));

        // A note-on is not a control change, even when its note number matches a mapped CC.
        send_midi(&engine, &[[0x90, 60, 100]]);
        render(&engine, &[], 0, 8);
        assert_eq!(seen.last_param(8), None);

        // Channel 0 (Omni) maps every channel.
        send_midi(&engine, &[[0xB5, 7, 127]]);
        render(&engine, &[], 0, 8);
        assert_eq!(seen.last_param(5), Some(1.0));

        // Channel 2 rejects a channel-1 CC and accepts a channel-2 CC.
        send_midi(&engine, &[[0xB0, 20, 127]]);
        render(&engine, &[], 0, 8);
        assert_eq!(seen.last_param(6), None);
        send_midi(&engine, &[[0xB1, 20, 64]]);
        render(&engine, &[], 0, 8);
        assert!((seen.last_param(6).unwrap() - 64.0 / 127.0).abs() < 1e-5);
    }

    #[test]
    fn bypass_mapping_switches_only_above_half() {
        let mut engine = Engine::new();
        let seen = Arc::new(Seen::default());
        let cell = probe_cell(2, 1.0, Vec::new(), &seen);
        let mut g = GraphDesc::default();
        g.nodes = vec![nd(NodeCell::new(1, None), StepKind::MidiIn, 0, 0), nd(cell.clone(), StepKind::Proc, 0, 0)];
        g.conns = vec![(1, MIDI_PIN, 2, MIDI_PIN)];
        g.midi_maps = vec![
            MidiMap { node: 2, param: -1, cc: 1, channel: 0, latch: false, lower: 0.0, upper: 1.0 },
            MidiMap { node: 2, param: -1, cc: 2, channel: 0, latch: false, lower: 0.5, upper: 0.5 },
        ];
        engine.set_plan(Plan::build(&g, 16, 0, 0));

        send_midi(&engine, &[[0xB0, 2, 100]]); // maps to exactly 0.5
        render(&engine, &[], 0, 8);
        assert!(!cell.bypass.load(Ordering::Relaxed), "0.5 does not bypass");
        send_midi(&engine, &[[0xB0, 1, 127]]);
        render(&engine, &[], 0, 8);
        assert!(cell.bypass.load(Ordering::Relaxed));
        send_midi(&engine, &[[0xB0, 1, 0]]);
        render(&engine, &[], 0, 8);
        assert!(!cell.bypass.load(Ordering::Relaxed));
    }

    #[test]
    fn test_tone_writes_a_440_hz_sine_onto_each_output_for_the_remaining_samples() {
        let sr = 48000.0;
        let step = std::f64::consts::TAU * 440.0 / sr;
        let mut out_a = vec![1.0f32; 6];
        let mut out_b = vec![0.0f32; 6];
        let left = std::sync::atomic::AtomicU32::new(3);
        let mut phase = 0.0;
        let ops = [out_a.as_mut_ptr(), out_b.as_mut_ptr()];
        mix_test_tone(&ops, 6, &mut phase, &left, sr);
        assert_eq!(left.load(Ordering::Relaxed), 0);
        for i in 0..3 {
            let s = (step * i as f64).sin() as f32 * 0.2;
            assert!((out_a[i] - (1.0 + s)).abs() < 1e-6, "sample {i}");
            assert!((out_b[i] - s).abs() < 1e-6, "sample {i}");
        }
        assert!(out_a[3..].iter().all(|&v| v == 1.0));
        assert!(out_b[3..].iter().all(|&v| v == 0.0));
        assert!((phase - step * 3.0).abs() < 1e-9);
    }

    #[test]
    fn test_tone_phase_wraps_only_above_sixty_four_cycles_and_zero_frames_do_nothing() {
        let inf = f64::INFINITY; // zero phase step isolates the wrap logic
        let threshold = std::f64::consts::TAU * 64.0;
        let out = [std::ptr::null_mut::<f32>(); 1];
        let left = std::sync::atomic::AtomicU32::new(1);

        let mut phase = std::f64::consts::TAU * 100.0;
        let left_zero = std::sync::atomic::AtomicU32::new(4);
        mix_test_tone(&out[..0], 0, &mut phase, &left_zero, inf);
        assert_eq!(phase, std::f64::consts::TAU * 100.0);
        assert_eq!(left_zero.load(Ordering::Relaxed), 4);
        let mut zero_frame_out = vec![0.0f32; 2];
        let zero_ops = [zero_frame_out.as_mut_ptr()];
        mix_test_tone(&zero_ops, 0, &mut phase, &left_zero, inf);
        assert_eq!(phase, std::f64::consts::TAU * 100.0);
        assert_eq!(left_zero.load(Ordering::Relaxed), 4);

        let mut phase = threshold;
        let mut buf = [0.0f32; 2];
        let ops = [buf.as_mut_ptr()];
        left.store(1, Ordering::Relaxed);
        mix_test_tone(&ops, 1, &mut phase, &left, inf);
        assert_eq!(phase, threshold);

        let mut phase = threshold + 1.0;
        left.store(1, Ordering::Relaxed);
        mix_test_tone(&ops, 0, &mut phase, &left, inf);
        assert_eq!(phase, threshold + 1.0);
        mix_test_tone(&ops, 1, &mut phase, &left, inf);
        assert!((phase - 1.0).abs() < 1e-9, "phase was {phase}");

        let mut phase = 10.0;
        left.store(1, Ordering::Relaxed);
        mix_test_tone(&ops, 1, &mut phase, &left, inf);
        assert_eq!(phase, 10.0);
    }

    #[test]
    fn callbacks_disable_denormal_arithmetic_even_when_repeated() {
        let engine = Engine::new();
        let _ = render(&engine, &[], 0, 8);
        let _ = render(&engine, &[], 0, 8);
        let tiny = std::hint::black_box(f32::from_bits(1));
        let one = std::hint::black_box(1.0f32);
        assert_eq!(tiny * one, 0.0, "denormal results should flush to zero inside the audio thread");
    }

    #[test]
    fn engine_accessors_follow_device_info_and_close_clears_it() {
        let mut engine = Engine::new();
        assert!(!engine.running);
        engine.running = true;
        engine.shared.cpu.store(0.5f32.to_bits(), Ordering::Relaxed);
        engine.info = Some(DeviceInfo { sample_rate: 48000.0, block: 128, active_ins: vec![0, 1], active_outs: vec![0], ..Default::default() });
        assert_eq!((engine.sample_rate(), engine.block(), engine.active_ins(), engine.active_outs()), (48000.0, 128, 2, 1));
        assert_eq!(engine.cpu(), 0.5);
        engine.stop();
        assert!(!engine.running);
        assert_eq!(engine.cpu(), 0.0);
        assert!(engine.info.is_some(), "stop leaves the device info available");
        engine.running = true;
        engine.shared.cpu.store(0.25f32.to_bits(), Ordering::Relaxed);
        engine.close();
        assert!(!engine.running);
        assert_eq!(engine.cpu(), 0.0);
        assert!(engine.info.is_none());
        assert!(engine.start().is_err());
    }

    #[test]
    fn opening_a_mixed_route_with_a_missing_asio_driver_reports_the_driver_error() {
        let mut cfg = AudioConfig::default();
        cfg.backend = "Windows Audio".into();
        cfg.input_backend = "ASIO".into();
        cfg.input_device = "no-such-asio-driver-xyz".into();
        cfg.device = "no-such-windows-output-xyz".into();
        let mut engine = Engine::new();
        let err = engine.open(&cfg, 0).expect_err("the ASIO driver does not exist");
        assert!(err.contains("ASIO driver") && err.contains("no-such-asio-driver-xyz"), "unexpected error: {err}");
        assert!(engine.info.is_none() && engine.device.is_none());

        // A playback mixed route fails on the ASIO side too.
        cfg.backend = "ASIO".into();
        cfg.input_backend = "Windows Audio".into();
        cfg.device = "no-such-asio-driver-xyz".into();
        cfg.input_device = "no-such-windows-input-xyz".into();
        let err = engine.open(&cfg, 0).expect_err("the ASIO driver does not exist");
        assert!(err.contains("ASIO driver") && err.contains("no-such-asio-driver-xyz"), "unexpected error: {err}");
    }
}
