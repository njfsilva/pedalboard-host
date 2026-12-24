//! The patch model: processor boxes, their connections and parameter mappings, conversion to and
//! from the .pdl patch XML, and the description the audio engine builds its plan from.

use crate::builtins::{self, Builtin, Kind};
use crate::engine::latency::NodeLatency;
use crate::engine::{GraphDesc, MidiMap, NodeCell, NodeDesc, OscMap, StepKind, MIDI_PIN};
use crate::pdl::{b64_decode, b64_encode, xml_from_binary, xml_to_binary, El};
use crate::plugins::{self, PluginInfo, PluginUi};
use egui::{pos2, Pos2, Vec2};
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub const AUDIO_IN: &str = "Audio Input";
pub const AUDIO_OUT: &str = "Audio Output";
pub const MIDI_IN: &str = "Midi Input";
pub const OSC_IN: &str = "OSC Input";

/// Default box positions are written for a 1024×580 window and scaled (truncated) to the real
/// window size (0x14002cc30, 0x14007b120).
pub fn default_pos(name: &str, window: Vec2) -> Pos2 {
    let (x, y) = match name {
        AUDIO_IN => (10.0, 10.0),
        MIDI_IN => (10.0, 120.0),
        OSC_IN => (10.0, 215.0),
        AUDIO_OUT => (892.0, 10.0),
        _ => (10.0, 10.0),
    };
    pos2((x * window.x / 1024.0).floor(), (y * window.y / 580.0).floor())
}

pub enum NodeKind {
    AudioIn,
    AudioOut,
    MidiIn,
    OscIn,
    Builtin(Builtin),
    Plugin(Box<dyn PluginUi>),
    /// A plugin that couldn't be loaded; its saved state is kept so saving doesn't lose it.
    Missing { state: String, program: i32 },
}

pub struct Node {
    pub id: u32,
    pub kind: NodeKind,
    pub info: PluginInfo,
    pub pos: Pos2,
    pub cell: Arc<NodeCell>,
    pub ins: usize,
    pub outs: usize,
    /// The name the person gave the box (the patch's `UserNames`); empty for none.
    pub user_name: String,
    /// Library preset selected on this instance, and the program it was loaded over.
    pub user_preset: Option<(i32, String)>,
    /// 0 = Omni. Saved as the FILTER's MIDIChannel (0x14002dafe).
    pub midi_channel: u8,
    /// Address that delivers MIDI notes over OSC. Empty means none. Saved as oscMIDIAddress.
    pub osc_midi: String,
    /// Last editor position and whether it was open (uiLastX/uiLastY/windowOpen, 0x14002d9e0).
    pub ui_x: i32,
    pub ui_y: i32,
    pub window_open: bool,
}

impl Node {
    pub fn name(&self) -> &str {
        &self.info.name
    }
    /// What the box's title shows: the person's name for it, or the processor's own.
    pub fn title(&self) -> &str {
        if self.user_name.is_empty() { &self.info.name } else { &self.user_name }
    }
    pub fn is_io(&self) -> bool {
        matches!(self.kind, NodeKind::AudioIn | NodeKind::AudioOut | NodeKind::MidiIn | NodeKind::OscIn)
    }
    /// Every processor has a "param" input pin: MIDI and parameter mappings arrive there.
    pub fn param_in(&self) -> bool {
        !self.is_io()
    }
    pub fn param_out(&self) -> bool {
        matches!(self.kind, NodeKind::MidiIn | NodeKind::OscIn)
    }
    pub fn in_pins(&self) -> usize {
        self.ins + self.param_in() as usize
    }
    pub fn out_pins(&self) -> usize {
        self.outs + self.param_out() as usize
    }
    pub fn in_channel(&self, pin: usize) -> u32 {
        if pin < self.ins { pin as u32 } else { MIDI_PIN }
    }
    pub fn out_channel(&self, pin: usize) -> u32 {
        if pin < self.outs { pin as u32 } else { MIDI_PIN }
    }
    pub fn in_pin(&self, ch: u32) -> Option<usize> {
        if ch == MIDI_PIN { self.param_in().then_some(self.ins) } else { ((ch as usize) < self.ins).then_some(ch as usize) }
    }
    pub fn out_pin(&self, ch: u32) -> Option<usize> {
        if ch == MIDI_PIN { self.param_out().then_some(self.outs) } else { ((ch as usize) < self.outs).then_some(ch as usize) }
    }
    /// The label the plugin gives a channel, if any. IgnorePinNames (0x140073d10) keeps the
    /// plain "Input N"/"Output N" names instead.
    fn plugin_pin_name(&self, input: bool, pin: usize) -> Option<String> {
        let NodeKind::Plugin(p) = &self.kind else { return None };
        let name = if input { p.input_name(pin as i32) } else { p.output_name(pin as i32) };
        let name = name.trim();
        (!name.is_empty()).then(|| name.to_string())
    }
    /// Channel names as the original's graph I/O processors report them, with plugin pin names
    /// shown unless "Ignore plugin pin names" is on (0x140073d10: AudioProcessor vtable slots
    /// 0x30/0x38 when IgnorePinNames is false, otherwise "Input N"/"Output N").
    pub fn in_name(&self, pin: usize, ignore_pin_names: bool) -> String {
        if pin >= self.ins {
            return "param".into();
        }
        if !ignore_pin_names {
            if let Some(name) = self.plugin_pin_name(true, pin) {
                return name;
            }
        }
        match self.kind {
            NodeKind::AudioOut => format!("Output {}", pin + 1),
            _ => format!("Input {}", pin + 1),
        }
    }
    pub fn out_name(&self, pin: usize, ignore_pin_names: bool) -> String {
        if pin >= self.outs {
            return "param".into();
        }
        if !ignore_pin_names {
            if let Some(name) = self.plugin_pin_name(false, pin) {
                return name;
            }
        }
        match self.kind {
            NodeKind::AudioIn => format!("Input {}", pin + 1),
            _ => format!("Output {}", pin + 1),
        }
    }
    pub fn bypassed(&self) -> bool {
        self.cell.bypass.load(Ordering::Relaxed)
    }
    pub fn latency(&self) -> NodeLatency {
        if self.bypassed() {
            return NodeLatency::PassThrough { generates_audio: false };
        }
        match &self.kind {
            NodeKind::Plugin(p) => NodeLatency::Process { samples: p.latency(), generates_audio: self.ins == 0 || self.info.is_instrument },
            NodeKind::Builtin(b) if matches!(b.kind, Kind::Level | Kind::Looper) => NodeLatency::PassThrough { generates_audio: b.kind == Kind::Looper },
            NodeKind::Builtin(_) => NodeLatency::Process { samples: 0, generates_audio: self.ins == 0 },
            _ => NodeLatency::Silent,
        }
    }
    pub fn set_bypass(&self, on: bool) {
        self.cell.bypass.store(on, Ordering::Relaxed);
    }
    pub fn num_params(&self) -> i32 {
        match &self.kind {
            NodeKind::Builtin(b) => b.kind.params().len() as i32,
            NodeKind::Plugin(p) => p.num_params(),
            _ => 0,
        }
    }
    pub fn param_name(&self, i: i32) -> String {
        match &self.kind {
            NodeKind::Builtin(b) => b.kind.params().get(i as usize).map(|s| s.to_string()).unwrap_or_default(),
            NodeKind::Plugin(p) => p.param_name(i),
            _ => String::new(),
        }
    }
    pub fn param_value(&self, i: i32) -> f32 {
        match &self.kind {
            NodeKind::Builtin(b) => b.param_value(i),
            NodeKind::Plugin(p) => p.param_value(i),
            _ => 0.0,
        }
    }
    pub fn set_param(&mut self, i: i32, v: f32) {
        match &mut self.kind {
            NodeKind::Builtin(b) => b.set_param(i, v),
            NodeKind::Plugin(p) => p.set_param(i, v),
            _ => {}
        }
    }
    pub fn plugin(&mut self) -> Option<&mut Box<dyn PluginUi>> {
        match &mut self.kind {
            NodeKind::Plugin(p) => Some(p),
            _ => None,
        }
    }
    pub fn program(&self) -> i32 {
        match &self.kind {
            NodeKind::Plugin(p) => p.program(),
            NodeKind::Missing { program, .. } => *program,
            _ => 0,
        }
    }
    pub fn user_preset_name(&self) -> Option<&str> {
        self.user_preset.as_ref().filter(|(program, _)| *program == self.program()).map(|(_, name)| name.as_str())
    }
    fn step_kind(&self) -> StepKind {
        match self.kind {
            NodeKind::AudioIn => StepKind::AudioIn,
            NodeKind::AudioOut => StepKind::AudioOut,
            NodeKind::MidiIn => StepKind::MidiIn,
            NodeKind::OscIn => StepKind::OscIn,
            _ => StepKind::Proc,
        }
    }
    /// The processor's state as the base64 text stored in a FILTER's STATE element.
    pub fn state_b64(&mut self) -> Option<String> {
        match &mut self.kind {
            NodeKind::Builtin(b) => b.get_state().map(|e| b64_encode(&xml_to_binary(&e))),
            NodeKind::Plugin(p) => {
                let s = p.get_state();
                (!s.is_empty()).then(|| b64_encode(&s))
            }
            NodeKind::Missing { state, .. } => (!state.is_empty()).then(|| state.clone()),
            _ => None,
        }
    }
    fn restore_patch_state(&mut self, text: &str, program: i32) -> bool {
        // Select the slot before applying the saved edits to it.
        if let Some(p) = self.plugin() {
            if (0..p.num_programs()).contains(&program) && p.program() != program {
                p.set_program(program);
            }
        }
        if text.is_empty() || self.is_io() || matches!(self.kind, NodeKind::Missing { .. }) {
            return true;
        }
        let Some(data) = b64_decode(text.trim()) else { return false };
        if data.is_empty() {
            return true;
        }
        match &mut self.kind {
            NodeKind::Builtin(b) => match xml_from_binary(&data) {
                Some(e) => {
                    b.set_state(&e);
                    true
                }
                None => false,
            },
            NodeKind::Plugin(p) => {
                if !p.set_state(&data) {
                    return false;
                }
                if (0..p.num_programs()).contains(&program) && p.program() != program {
                    p.select_program_after_state(program);
                }
                true
            }
            _ => false,
        }
    }
}

/// What node creation needs to know about the running device and the window.
pub struct Ctx {
    pub sample_rate: f64,
    pub block: usize,
    pub dev_ins: usize,
    pub dev_outs: usize,
    pub window: Vec2,
    /// Audio Input, Midi Input and OSC Input boxes enabled in Misc Settings.
    pub audio_in: bool,
    pub midi_in: bool,
    pub osc_in: bool,
}

pub fn internal_info(name: &str, ins: usize, outs: usize) -> PluginInfo {
    PluginInfo {
        name: name.into(),
        format: "Internal".into(),
        manufacturer: "Internal".into(),
        version: "1.00".into(),
        num_inputs: ins as u32,
        num_outputs: outs as u32,
        ..Default::default()
    }
}

fn info_el(i: &PluginInfo) -> El {
    El::new("PLUGIN")
        .attr("name", &i.name)
        .attr("descriptiveName", &i.name)
        .attr("format", &i.format)
        .attr("category", &i.category)
        .attr("manufacturer", &i.manufacturer)
        .attr("version", &i.version)
        .attr("file", &i.file)
        .attr("uid", &i.uid)
        .attr("isInstrument", i.is_instrument as i32)
        .attr("fileTime", 0)
        .attr("numInputs", i.num_inputs)
        .attr("numOutputs", i.num_outputs)
}

fn info_from(e: &El) -> PluginInfo {
    let s = |k: &str| e.get(k).unwrap_or("").to_string();
    PluginInfo {
        name: s("name"),
        format: s("format"),
        category: s("category"),
        manufacturer: s("manufacturer"),
        version: s("version"),
        file: s("file"),
        uid: s("uid"),
        is_instrument: e.get_b("isInstrument", false),
        num_inputs: e.get_i("numInputs", 0).max(0) as u32,
        num_outputs: e.get_i("numOutputs", 0).max(0) as u32,
    }
}

#[derive(Default)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub conns: Vec<(u32, u32, u32, u32)>,
    pub midi_maps: Vec<MidiMap>,
    pub osc_maps: Vec<OscMap>,
    pub next_id: u32,
}

impl Graph {
    /// An empty patch: just the enabled I/O boxes, unconnected.
    pub fn new_default(ctx: &Ctx) -> Graph {
        let mut g = Graph { next_id: 1, ..Default::default() };
        g.ensure_io(ctx);
        g
    }

    pub fn node(&self, id: u32) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }
    pub fn node_mut(&mut self, id: u32) -> Option<&mut Node> {
        self.nodes.iter_mut().find(|n| n.id == id)
    }

    fn alloc_id(&mut self) -> u32 {
        self.next_id = self.next_id.max(1);
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn io_node(id: u32, name: &str, ctx: &Ctx, pos: Pos2) -> Node {
        let (kind, ins, outs) = match name {
            AUDIO_IN => (NodeKind::AudioIn, 0, ctx.dev_ins),
            AUDIO_OUT => (NodeKind::AudioOut, ctx.dev_outs, 0),
            MIDI_IN => (NodeKind::MidiIn, 0, 0),
            _ => (NodeKind::OscIn, 0, 0),
        };
        Node { id, kind, info: internal_info(name, ins, outs), pos, cell: NodeCell::new(id, None), ins, outs, user_name: String::new(), user_preset: None, midi_channel: 0, osc_midi: String::new(), ui_x: 0, ui_y: 0, window_open: false }
    }

    /// Adds or removes the I/O boxes to match the Misc Settings toggles. Returns removed nodes.
    pub fn ensure_io(&mut self, ctx: &Ctx) -> Vec<Node> {
        let mut removed = Vec::new();
        for (name, on) in [(AUDIO_IN, ctx.audio_in), (AUDIO_OUT, true), (MIDI_IN, ctx.midi_in), (OSC_IN, ctx.osc_in)] {
            let id = self.nodes.iter().find(|n| n.is_io() && n.name() == name).map(|n| n.id);
            match (id, on) {
                (None, true) => {
                    let id = self.alloc_id();
                    self.nodes.push(Self::io_node(id, name, ctx, default_pos(name, ctx.window)));
                }
                (Some(id), false) => removed.extend(self.remove(id)),
                _ => {}
            }
        }
        removed
    }

    fn builtin_node(id: u32, kind: Kind, pos: Pos2, ctx: &Ctx) -> Node {
        let (b, mut p) = builtins::create(kind);
        p.prepare(ctx.sample_rate, ctx.block);
        let (ins, outs) = kind.io();
        Node { id, kind: NodeKind::Builtin(b), info: internal_info(kind.name(), ins, outs), pos, cell: NodeCell::new(id, Some(p)), ins, outs, user_name: String::new(), user_preset: None, midi_channel: 0, osc_midi: String::new(), ui_x: 0, ui_y: 0, window_open: false }
    }

    fn plugin_node(id: u32, info: &PluginInfo, pos: Pos2, ctx: &Ctx) -> Result<Node, String> {
        let _stage = crate::watchdog::enter(crate::watchdog::Stage::PluginLoad);
        let l = plugins::instantiate(info, ctx.sample_rate, ctx.block)?;
        let mut info = info.clone();
        info.num_inputs = l.ins as u32;
        info.num_outputs = l.outs as u32;
        Ok(Node { id, kind: NodeKind::Plugin(l.ui), info, pos, cell: NodeCell::new(id, Some(l.proc_)), ins: l.ins, outs: l.outs, user_name: String::new(), user_preset: None, midi_channel: 0, osc_midi: String::new(), ui_x: 0, ui_y: 0, window_open: false })
    }

    pub fn add_builtin(&mut self, kind: Kind, pos: Pos2, ctx: &Ctx) -> u32 {
        let id = self.alloc_id();
        self.nodes.push(Self::builtin_node(id, kind, pos, ctx));
        id
    }

    pub fn add_plugin(&mut self, info: &PluginInfo, pos: Pos2, ctx: &Ctx) -> Result<u32, String> {
        let id = self.next_id.max(1);
        let n = Self::plugin_node(id, info, pos, ctx)?;
        self.next_id = id + 1;
        self.nodes.push(n);
        Ok(id)
    }

    /// Removes a box with its connections and mappings.
    pub fn remove(&mut self, id: u32) -> Option<Node> {
        let i = self.nodes.iter().position(|n| n.id == id)?;
        self.conns.retain(|c| c.0 != id && c.2 != id);
        self.midi_maps.retain(|m| m.node != id);
        self.osc_maps.retain(|m| m.node != id);
        Some(self.nodes.remove(i))
    }

    /// Audio pins only join audio pins and param pins only param pins; no duplicates, no
    /// connection to the same box and no feedback loops.
    pub fn can_connect(&self, s: u32, sc: u32, d: u32, dc: u32) -> bool {
        if s == d || (sc == MIDI_PIN) != (dc == MIDI_PIN) || self.conns.contains(&(s, sc, d, dc)) {
            return false;
        }
        let (Some(a), Some(b)) = (self.node(s), self.node(d)) else { return false };
        a.out_pin(sc).is_some() && b.in_pin(dc).is_some() && !self.reaches(d, s)
    }

    fn reaches(&self, from: u32, to: u32) -> bool {
        let mut stack = vec![from];
        let mut seen = Vec::new();
        while let Some(n) = stack.pop() {
            if n == to {
                return true;
            }
            if !seen.contains(&n) {
                seen.push(n);
                stack.extend(self.conns.iter().filter(|c| c.0 == n).map(|c| c.2));
            }
        }
        false
    }

    pub fn connect(&mut self, s: u32, sc: u32, d: u32, dc: u32) -> bool {
        let ok = self.can_connect(s, sc, d, dc);
        if ok {
            self.conns.push((s, sc, d, dc));
        }
        ok
    }

    fn midi_input_id(&self) -> Option<u32> {
        self.nodes.iter().find(|n| matches!(n.kind, NodeKind::MidiIn)).map(|n| n.id)
    }

    /// True when Midi Input's param pin is cabled to this box (getMidiEnabledForNode, 0x14007a8c0).
    pub fn midi_from_input(&self, id: u32) -> bool {
        let Some(src) = self.midi_input_id() else { return false };
        self.conns.iter().any(|c| c.0 == src && c.1 == MIDI_PIN && c.2 == id && c.3 == MIDI_PIN)
    }

    /// The mappings window's "Override plugin's default MIDI behaviour" removes that cable when
    /// on and adds it when off (enableMidiForNode, 0x14007a740).
    pub fn set_midi_from_input(&mut self, id: u32, enabled: bool) {
        let Some(src) = self.midi_input_id() else { return };
        self.conns.retain(|c| !(c.0 == src && c.1 == MIDI_PIN && c.2 == id && c.3 == MIDI_PIN));
        if enabled {
            self.connect(src, MIDI_PIN, id, MIDI_PIN);
        }
    }

    /// Resizes the audio I/O boxes to the device's active channels and drops dangling cables.
    pub fn set_device_channels(&mut self, ins: usize, outs: usize) {
        for n in &mut self.nodes {
            match n.kind {
                NodeKind::AudioIn => n.outs = ins,
                NodeKind::AudioOut => n.ins = outs,
                _ => {}
            }
        }
        let nodes = &self.nodes;
        let pin_ok = |id: u32, ch: u32, out: bool| {
            nodes.iter().find(|n| n.id == id).is_some_and(|n| if out { n.out_pin(ch).is_some() } else { n.in_pin(ch).is_some() })
        };
        self.conns.retain(|c| pin_ok(c.0, c.1, true) && pin_ok(c.2, c.3, false));
    }

    pub fn desc(&self) -> GraphDesc {
        GraphDesc {
            nodes: self.nodes.iter().map(|n| NodeDesc {
                cell: n.cell.clone(),
                kind: n.step_kind(),
                ins: n.ins,
                outs: n.outs,
                midi_channel: n.midi_channel,
                osc_midi: crate::engine::osc_hash(&n.osc_midi),
                has_osc_midi: !n.osc_midi.is_empty(),
            }).collect(),
            conns: self.conns.clone(),
            midi_maps: self.midi_maps.clone(),
            osc_maps: self.osc_maps.clone(),
        }
    }

    /// Re-prepares every processor for a new rate or block size.
    ///
    /// # Safety
    /// The audio device must be stopped.
    pub unsafe fn prepare_all(&self, sample_rate: f64, block: usize) {
        for n in &self.nodes {
            if let Some(p) = n.cell.processor() {
                p.prepare(sample_rate, block);
            }
        }
    }

    /// Writes one `<Patch>` element as the original does (0x14007d3f0): the FILTERGRAPH, then
    /// `<Mappings>` holding the MIDI and OSC mappings, then `<UserNames>` with one
    /// `<Name id=".." val=".."/>` per box the person renamed.
    pub fn to_patch_el(&mut self, name: &str, tempo: f64) -> El {
        let mut fg = El::new("FILTERGRAPH");
        for n in &mut self.nodes {
            let mut f = El::new("FILTER")
                .attr("uid", n.id)
                .attr("x", n.pos.x.round())
                .attr("y", n.pos.y.round())
                .attr("uiLastX", n.ui_x)
                .attr("uiLastY", n.ui_y)
                .attr("windowOpen", n.window_open as i32);
            if !n.is_io() {
                f.set("MIDIChannel", n.midi_channel);
                if !n.osc_midi.is_empty() {
                    f.set("oscMIDIAddress", &n.osc_midi);
                }
            }
            f.set("program", n.program());
            if let Some(name) = n.user_preset_name() {
                f.set("userPreset", name);
            }
            if n.bypassed() {
                f.set("bypass", 1);
            }
            let state = n.state_b64();
            f = f.with_child(info_el(&n.info));
            if let Some(s) = state {
                let mut st = El::new("STATE");
                st.text = s;
                f = f.with_child(st);
            }
            fg = fg.with_child(f);
        }
        for c in &self.conns {
            fg = fg.with_child(El::new("CONNECTION").attr("srcFilter", c.0).attr("srcChannel", c.1).attr("dstFilter", c.2).attr("dstChannel", c.3));
        }
        let p = El::new("Patch").attr("name", name).attr("tempo", format!("{tempo:.2}")).with_child(fg);
        let mut maps = El::new("Mappings");
        for m in &self.midi_maps {
            maps = maps.with_child(
                El::new("MidiMapping")
                    .attr("pluginId", m.node)
                    .attr("parameterIndex", m.param)
                    .attr("cc", m.cc)
                    .attr("latch", m.latch as i32)
                    .attr("channel", m.channel)
                    .attr("lowerBound", m.lower)
                    .attr("upperBound", m.upper),
            );
        }
        for m in &self.osc_maps {
            maps = maps.with_child(
                El::new("OscMapping").attr("pluginId", m.node).attr("parameter", m.param).attr("address", &m.address).attr("parameterIndex", m.index),
            );
        }
        let mut names = El::new("UserNames");
        for n in self.nodes.iter().filter(|n| !n.user_name.is_empty()) {
            names = names.with_child(El::new("Name").attr("id", n.id).attr("val", &n.user_name));
        }
        p.with_child(maps).with_child(names)
    }

    /// Builds a patch from its `<Patch>` element (0x14007dd40). Plugins that fail to load are
    /// kept as placeholders and reported in the returned messages.
    pub fn from_patch_el(patch: &El, ctx: &Ctx) -> (Graph, Vec<String>) {
        let mut g = Graph { next_id: 1, ..Default::default() };
        let mut errors = Vec::new();
        let Some(fg) = patch.child("FILTERGRAPH") else {
            g.ensure_io(ctx);
            return (g, errors);
        };
        let mut alias: Vec<(u32, u32)> = Vec::new();
        let mut interceptor = None;
        for f in fg.named("FILTER") {
            let Some(pe) = f.child("PLUGIN") else { continue };
            let id = f.get_i("uid", 0).max(0) as u32;
            if g.node(id).is_some() {
                continue;
            }
            let info = info_from(pe);
            let mut pos = pos2(f.get_f("x", 10.0) as f32, f.get_f("y", 10.0) as f32);
            if pos.x <= 1.0 && pos.y <= 1.0 && (pos.x.fract() != 0.0 || pos.y.fract() != 0.0) {
                pos = pos2(pos.x * ctx.window.x, pos.y * ctx.window.y);
            }
            let state = f.child("STATE").map(|s| s.text.trim().to_string()).unwrap_or_default();
            let program = i32::try_from(f.get_i("program", -1)).unwrap_or(-1);
            g.next_id = g.next_id.max(id + 1);
            let mut node = if info.format.eq_ignore_ascii_case("Internal") {
                match info.name.as_str() {
                    "Midi Interceptor" => {
                        interceptor = Some(id);
                        continue;
                    }
                    n @ (AUDIO_IN | AUDIO_OUT | MIDI_IN | OSC_IN) => {
                        let on = match n {
                            AUDIO_IN => ctx.audio_in,
                            MIDI_IN => ctx.midi_in,
                            OSC_IN => ctx.osc_in,
                            _ => true,
                        };
                        if !on || g.nodes.iter().any(|x| x.name() == n && x.is_io()) {
                            continue;
                        }
                        Self::io_node(id, n, ctx, pos)
                    }
                    n => match Kind::from_name(n) {
                        Some(k) => Self::builtin_node(id, k, pos, ctx),
                        None => {
                            errors.push(format!("Unknown built-in processor: {n}"));
                            continue;
                        }
                    },
                }
            } else {
                match Self::plugin_node(id, &info, pos, ctx) {
                    Ok(n) => n,
                    Err(e) => {
                        errors.push(format!("{}: {e}", info.name));
                        let (ins, outs) = (info.num_inputs as usize, info.num_outputs as usize);
                        Node { id, kind: NodeKind::Missing { state: state.clone(), program }, info, pos, cell: NodeCell::new(id, None), ins, outs, user_name: String::new(), user_preset: None, midi_channel: 0, osc_midi: String::new(), ui_x: 0, ui_y: 0, window_open: false }
                    }
                }
            };
            if node.restore_patch_state(&state, program) {
                node.user_preset = f.get("userPreset").map(|name| (node.program(), name.to_owned()));
            } else {
                errors.push(format!("{} could not restore its saved settings.", node.name()));
            }
            node.set_bypass(f.get_b("bypass", false));
            node.midi_channel = f.get_i("MIDIChannel", 0).clamp(0, 16) as u8;
            node.osc_midi = f.get("oscMIDIAddress").unwrap_or("").trim().to_string();
            node.ui_x = f.get_i("uiLastX", 0) as i32;
            node.ui_y = f.get_i("uiLastY", 0) as i32;
            node.window_open = f.get_b("windowOpen", false);
            g.nodes.push(node);
        }
        if let Some(un) = patch.child("UserNames") {
            for e in un.named("Name") {
                let id = e.get_i("id", -1);
                let val = e.get("val").unwrap_or("").trim();
                if let Some(n) = g.nodes.iter_mut().find(|n| id >= 0 && n.id == id as u32) {
                    n.user_name = val.to_string();
                }
            }
        }
        // The original routes MIDI through a hidden interceptor box; join its cables to Midi Input.
        if let (Some(i), Some(m)) = (interceptor, g.nodes.iter().find(|n| matches!(n.kind, NodeKind::MidiIn)).map(|n| n.id)) {
            alias.push((i, m));
        }
        g.ensure_io(ctx);
        let map = |id: u32| alias.iter().find(|a| a.0 == id).map(|a| a.1).unwrap_or(id);
        for c in fg.named("CONNECTION") {
            let geti = |k: &str| c.get_i(k, -1).max(0) as u32;
            let (s, sc, d, dc) = (map(geti("srcFilter")), geti("srcChannel"), map(geti("dstFilter")), geti("dstChannel"));
            g.connect(s, sc, d, dc);
        }
        let mut found = Vec::new();
        patch.find_all("MidiMapping", &mut found);
        for m in found {
            let node = m.get_i("pluginId", -1).max(0) as u32;
            if g.node(node).is_some() {
                g.midi_maps.push(MidiMap {
                    node,
                    param: m.get_i("parameterIndex", 0) as i32,
                    cc: m.get_i("cc", 0).clamp(0, 127) as u8,
                    channel: m.get_i("channel", 0).clamp(0, 16) as u8,
                    latch: m.get_b("latch", false),
                    lower: m.get_f("lowerBound", 0.0) as f32,
                    upper: m.get_f("upperBound", 1.0) as f32,
                });
            }
        }
        let mut found = Vec::new();
        patch.find_all("OscMapping", &mut found);
        for m in found {
            let node = m.get_i("pluginId", -1).max(0) as u32;
            if g.node(node).is_some() {
                // The original writes the plugin parameter as "parameter" and the float's place in
                // the message as "parameterIndex" (0x140058ef0). Older rebuild files stored the
                // plugin parameter in parameterIndex and had no "parameter".
                let (param, index) = if m.get("parameter").is_some() {
                    (m.get_i("parameter", 0) as i32, m.get_i("parameterIndex", 0).clamp(0, 65535) as u16)
                } else {
                    (m.get_i("parameterIndex", 0) as i32, 0)
                };
                g.osc_maps.push(OscMap { node, param, index, address: m.get("address").unwrap_or("").to_string() });
            }
        }
        (g, errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resaving_a_patch_with_an_unavailable_vst_keeps_its_program_preset_and_sound() {
        let ctx = Ctx { sample_rate: 48000.0, block: 256, dev_ins: 2, dev_outs: 2, window: Vec2::ZERO, audio_in: false, midi_in: false, osc_in: false };
        let patch = El::parse(r#"<Patch><FILTERGRAPH><FILTER uid="7" program="3" userPreset="Warm &amp; Wide">
            <PLUGIN format="VST" file="Unavailable.dll"/><STATE>3.PIZa</STATE>
            </FILTER></FILTERGRAPH></Patch>"#).unwrap();
        let (mut graph, errors) = Graph::from_patch_el(&patch, &ctx);
        assert_eq!(errors.len(), 1);
        let saved = graph.to_patch_el("Song", 120.0);
        let f = saved.child("FILTERGRAPH").unwrap().named("FILTER").find(|f| f.get("uid") == Some("7")).unwrap();
        assert_eq!(f.get("userPreset"), Some("Warm & Wide"));
        assert_eq!(f.get_i("program", 0), 3);
        assert_eq!(f.child("STATE").unwrap().text, "3.PIZa");
    }

    #[test]
    #[ignore = "requires FabFilter Pro-L 2, with PRO_L_VST3 pointing to the installed plug-in"]
    fn vst3_patch_recalls_each_preset_with_edits_saved_before_the_next_audio_block() {
        use crate::engine::{ProcessArgs, Transport};
        use crate::presets::{Bar, Cache};
        let path = std::path::PathBuf::from(std::env::var_os("PRO_L_VST3").expect("set PRO_L_VST3"));
        let info = plugins::scan_file(&path).unwrap().remove(0);
        let ctx = Ctx { sample_rate: 48000.0, block: 256, dev_ins: 2, dev_outs: 2, window: Vec2::ZERO, audio_in: false, midi_in: false, osc_in: false };
        let dir = std::env::temp_dir().join(format!("pedalhost-vst3-recall-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut graph = Graph::new_default(&ctx);
        let mut expected = Vec::new();
        for (name, value) in [("Quiet", 0.25), ("Loud", 0.75)] {
            let id = graph.add_plugin(&info, Pos2::ZERO, &ctx).unwrap();
            let n = graph.node_mut(id).unwrap();
            let gain = (0..n.num_params()).find(|&i| n.param_name(i) == "Gain").unwrap();
            let mut bar = Bar::default();
            bar.fill(n, &dir);
            n.set_param(gain, 0.5);
            bar.text = name.to_owned();
            bar.save(n, &dir).unwrap();
            bar.relist(&dir);
            let item = bar.items.iter().rposition(|s| s == name).unwrap();
            bar.pick(n, item, &dir, &mut Cache::new()).unwrap();
            n.set_param(gain, value);
            expected.push((id, gain, name, value));
        }
        let saved = graph.to_patch_el("Song", 120.0).to_document();
        drop(graph);
        let (mut recalled, errors) = Graph::from_patch_el(&El::parse(&saved).unwrap(), &ctx);
        assert!(errors.is_empty(), "{errors:?}");
        for &(id, gain, name, value) in &expected {
            let n = recalled.node_mut(id).unwrap();
            let mut bar = Bar::default();
            bar.fill(n, &dir);
            assert_eq!(bar.text, name);
            assert_eq!(bar.items[bar.ticked().unwrap()], name);
            assert!((n.param_value(gain) - value).abs() < 0.0001, "{name}: recalled gain {}", n.param_value(gain));
            let input = vec![0.0; ctx.block];
            let mut output = vec![vec![0.0; ctx.block]; n.outs];
            let inputs = vec![input.as_ptr(); n.ins];
            let outputs: Vec<_> = output.iter_mut().map(|ch| ch.as_mut_ptr()).collect();
            let transport = Transport { playing: true, tempo: 120.0, sample_pos: 0, sample_rate: ctx.sample_rate, num: 4, den: 4 };
            // This isolated graph has no audio driver. Render a block to consume the restored edits.
            unsafe { n.cell.processor().unwrap() }.process(&ProcessArgs { inputs: &inputs, outputs: &outputs, frames: ctx.block, midi_in: &[], transport: &transport });
        }
        let processed = recalled.to_patch_el("Song", 120.0);
        drop(recalled);
        let (recalled, errors) = Graph::from_patch_el(&processed, &ctx);
        assert!(errors.is_empty(), "{errors:?}");
        for (id, gain, name, value) in expected {
            let n = recalled.node(id).unwrap();
            assert!((n.param_value(gain) - value).abs() < 0.0001, "{name}: processed gain {}", n.param_value(gain));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn patch_keeps_box_names_and_nests_mappings_like_the_original() {
        let ctx = Ctx { sample_rate: 44100.0, block: 256, dev_ins: 2, dev_outs: 2, window: Vec2::new(1024.0, 580.0), audio_in: true, midi_in: true, osc_in: true };
        let mut g = Graph::new_default(&ctx);
        let out = g.nodes.iter_mut().find(|n| matches!(n.kind, NodeKind::AudioOut)).unwrap();
        out.user_name = "Amp".into();
        let id = out.id;
        g.midi_maps.push(MidiMap { node: id, param: -1, cc: 7, channel: 1, latch: false, lower: 0.0, upper: 1.0 });
        g.osc_maps.push(OscMap { node: id, param: -1, index: 0, address: "/amp".into() });

        let el = g.to_patch_el("Song", 120.0);
        let maps = el.child("Mappings").expect("Mappings element");
        assert_eq!((maps.named("MidiMapping").count(), maps.named("OscMapping").count()), (1, 1));
        let names: Vec<&El> = el.child("UserNames").expect("UserNames element").named("Name").collect();
        assert_eq!(names.len(), 1);
        assert_eq!((names[0].get_i("id", -1), names[0].get("val")), (id as i64, Some("Amp")));

        let (back, errors) = Graph::from_patch_el(&El::parse(&el.to_document()).unwrap(), &ctx);
        assert!(errors.is_empty());
        assert_eq!(back.node(id).map(|n| (n.title(), n.name())), Some(("Amp", AUDIO_OUT)));
        assert!(back.nodes.iter().filter(|n| n.id != id).all(|n| n.user_name.is_empty() && n.title() == n.name()));
        assert_eq!((back.midi_maps.len(), back.osc_maps.len()), (1, 1));
    }

    struct NamedPlugin {
        ins: Vec<String>,
        outs: Vec<String>,
    }

    impl PluginUi for NamedPlugin {
        fn name(&self) -> String { "Named".into() }
        fn num_params(&self) -> i32 { 0 }
        fn param_name(&self, _: i32) -> String { String::new() }
        fn param_value(&self, _: i32) -> f32 { 0.0 }
        fn param_text(&self, _: i32) -> String { String::new() }
        fn set_param(&mut self, _: i32, _: f32) {}
        fn num_programs(&self) -> i32 { 0 }
        fn program(&self) -> i32 { 0 }
        fn set_program(&mut self, _: i32) {}
        fn program_name(&self, _: i32) -> String { String::new() }
        fn get_state(&mut self) -> Vec<u8> { Vec::new() }
        fn set_state(&mut self, _: &[u8]) -> bool { true }
        fn has_editor(&self) -> bool { false }
        fn open_editor(&mut self, _: isize, _: bool, _: bool) -> Result<(), String> { Ok(()) }
        fn editor_open(&self) -> bool { false }
        fn close_editor(&mut self) {}
        fn idle(&mut self) -> bool { false }
        fn latency(&self) -> u32 { 0 }
        fn input_name(&self, i: i32) -> String { self.ins.get(i as usize).cloned().unwrap_or_default() }
        fn output_name(&self, i: i32) -> String { self.outs.get(i as usize).cloned().unwrap_or_default() }
    }

    #[test]
    fn plugin_pin_names_show_unless_ignored_with_input_n_fallback() {
        let info = internal_info("Named", 2, 2);
        let node = Node {
            id: 9,
            kind: NodeKind::Plugin(Box::new(NamedPlugin {
                ins: vec!["Guitar".into(), "".into()],
                outs: vec!["Amp L".into(), "Amp R".into()],
            })),
            info,
            pos: Pos2::ZERO,
            cell: NodeCell::new(9, None),
            ins: 2,
            outs: 2,
            user_name: String::new(),
            user_preset: None,
            midi_channel: 0,
            osc_midi: String::new(),
            ui_x: 0,
            ui_y: 0,
            window_open: false,
        };
        // IgnorePinNames off (default): plugin labels, or "Input N"/"Output N" where it gives none.
        assert_eq!(node.in_name(0, false), "Guitar");
        assert_eq!(node.in_name(1, false), "Input 2");
        assert_eq!(node.out_name(0, false), "Amp L");
        assert_eq!(node.out_name(1, false), "Amp R");
        // IgnorePinNames on: always the plain names, as 0x140073d10 does.
        assert_eq!(node.in_name(0, true), "Input 1");
        assert_eq!(node.out_name(1, true), "Output 2");
        assert_eq!(node.in_name(2, false), "param");
        assert_eq!(node.out_name(2, true), "param");
    }

    fn ctx() -> Ctx {
        Ctx { sample_rate: 48000.0, block: 256, dev_ins: 2, dev_outs: 2, window: Vec2::new(1024.0, 580.0), audio_in: true, midi_in: true, osc_in: true }
    }

    #[test]
    fn default_io_boxes_sit_at_the_originals_scaled_positions() {
        let w = Vec2::new(1024.0, 580.0);
        assert_eq!(default_pos(AUDIO_IN, w), pos2(10.0, 10.0));
        assert_eq!(default_pos(AUDIO_OUT, w), pos2(892.0, 10.0));
        assert_eq!(default_pos(MIDI_IN, w), pos2(10.0, 120.0));
        assert_eq!(default_pos(OSC_IN, w), pos2(10.0, 215.0));
        assert_eq!(default_pos("Other", w), pos2(10.0, 10.0));
        // Positions are written for 1024x580 and truncated to the real window.
        let half = Vec2::new(512.0, 290.0);
        assert_eq!(default_pos(AUDIO_OUT, half), pos2(446.0, 5.0));
        assert_eq!(default_pos(OSC_IN, half), pos2(5.0, 107.0));

        let g = Graph::new_default(&ctx());
        let names: Vec<&str> = g.nodes.iter().map(|n| n.name()).collect();
        assert_eq!(names, [AUDIO_IN, AUDIO_OUT, MIDI_IN, OSC_IN]);
        let ai = g.nodes.iter().find(|n| n.name() == AUDIO_IN).unwrap();
        let ao = g.nodes.iter().find(|n| n.name() == AUDIO_OUT).unwrap();
        assert_eq!((ai.ins, ai.outs, ao.ins, ao.outs), (0, 2, 2, 0));
        assert!(unsafe { ai.cell.processor() }.is_none());
    }

    #[test]
    fn io_boxes_and_removed_nodes_clean_up_their_cables_and_mappings() {
        let mut g = Graph::new_default(&ctx());
        let level = g.add_builtin(Kind::Level, Pos2::ZERO, &ctx());
        let ai = g.nodes.iter().find(|n| n.name() == AUDIO_IN).unwrap().id;
        let ao = g.nodes.iter().find(|n| n.name() == AUDIO_OUT).unwrap().id;
        assert!(g.connect(ai, 0, level, 0));
        assert!(g.connect(level, 1, ao, 1));
        g.midi_maps.push(MidiMap { node: level, param: 0, cc: 7, channel: 1, latch: false, lower: 0.0, upper: 1.0 });
        g.osc_maps.push(OscMap { node: level, param: 0, index: 0, address: "/lvl".into() });
        assert_eq!(g.remove(level).map(|n| n.id), Some(level));
        assert!(g.remove(level).is_none());
        assert!(g.conns.is_empty() && g.midi_maps.is_empty() && g.osc_maps.is_empty());

        // Turning off MIDI Input in Misc Settings removes its box and its cables.
        let midi = g.nodes.iter().find(|n| n.name() == MIDI_IN).unwrap().id;
        let l2 = g.add_builtin(Kind::Level, Pos2::ZERO, &ctx());
        assert!(g.connect(midi, MIDI_PIN, l2, MIDI_PIN));
        let mut c = ctx();
        c.midi_in = false;
        let removed = g.ensure_io(&c);
        assert_eq!(removed.iter().map(|n| n.id).collect::<Vec<_>>(), vec![midi]);
        assert!(g.node(midi).is_none());
        assert!(g.conns.is_empty());
        c.audio_in = false;
        assert_eq!(g.ensure_io(&c).len(), 1);
        assert!(!g.nodes.iter().any(|n| matches!(n.kind, NodeKind::AudioIn)));
        // Asking again changes nothing.
        assert!(g.ensure_io(&c).is_empty());
    }

    #[test]
    fn connections_reject_wrong_pin_types_duplicates_and_feedback_loops() {
        let mut g = Graph::new_default(&ctx());
        let ai = g.nodes.iter().find(|n| n.name() == AUDIO_IN).unwrap().id;
        let ao = g.nodes.iter().find(|n| n.name() == AUDIO_OUT).unwrap().id;
        let l1 = g.add_builtin(Kind::Level, Pos2::ZERO, &ctx());
        let l2 = g.add_builtin(Kind::Level, Pos2::ZERO, &ctx());
        assert!(g.connect(ai, 0, l1, 0));
        assert!(!g.connect(ai, 0, l1, 0), "duplicate cables are refused");
        assert!(!g.connect(ai, 0, ai, 0), "a box can't connect to itself");
        assert!(!g.connect(ai, 0, l1, MIDI_PIN), "audio and param pins don't mix");
        assert!(!g.connect(ai, 99, l1, 0), "out-of-range pins are refused");
        assert!(!g.connect(ao, 0, l1, 0), "Audio Output has no output pins");
        assert!(!g.connect(l1, 0, ai, 0), "Audio Input has no input pins");
        assert!(g.connect(l1, 0, l2, 0));
        assert!(g.connect(l2, 1, ao, 1));
        assert!(!g.connect(l2, 0, l1, 0), "feedback loops are refused");

        // MIDI Input's param pin toggles through the override rule.
        let midi = g.nodes.iter().find(|n| n.name() == MIDI_IN).unwrap().id;
        assert!(!g.midi_from_input(l1));
        g.set_midi_from_input(l1, true);
        assert!(g.midi_from_input(l1));
        assert_eq!(g.conns.iter().filter(|c| **c == (midi, MIDI_PIN, l1, MIDI_PIN)).count(), 1);
        g.set_midi_from_input(l1, true);
        assert_eq!(g.conns.iter().filter(|c| **c == (midi, MIDI_PIN, l1, MIDI_PIN)).count(), 1, "enabling twice doesn't duplicate");
        g.set_midi_from_input(l1, false);
        assert!(!g.midi_from_input(l1));

        // Shrinking the device to one active output drops cables on removed pins.
        assert!(g.connect(l2, 0, ao, 0));
        assert!(g.connect(l1, 1, ao, 1));
        g.set_device_channels(2, 1);
        assert_eq!(ao_node(&g).ins, 1);
        assert!(!g.conns.iter().any(|c| c.2 == ao && c.3 == 1));
        assert!(g.conns.iter().any(|c| c.2 == ao && c.3 == 0));
    }

    fn ao_node(g: &Graph) -> &Node {
        g.nodes.iter().find(|n| n.name() == AUDIO_OUT).unwrap()
    }

    #[test]
    fn builtin_state_midi_channel_bypass_and_cables_round_trip_through_patch_xml() {
        let c = ctx();
        let mut g = Graph::new_default(&c);
        let ai = g.nodes.iter().find(|n| n.name() == AUDIO_IN).unwrap().id;
        let ao = g.nodes.iter().find(|n| n.name() == AUDIO_OUT).unwrap().id;
        let level = g.add_builtin(Kind::Level, Pos2::new(40.0, 60.0), &c);
        assert!(g.connect(ai, 0, level, 0));
        assert!(g.connect(level, 1, ao, 1));
        {
            let n = g.node_mut(level).unwrap();
            n.set_param(0, 0.75);
            n.midi_channel = 3;
            n.osc_midi = "/lvl".into();
            n.user_preset = Some((0, "Warm".into()));
            n.set_bypass(true);
            n.ui_x = 120;
            n.ui_y = 80;
            n.window_open = true;
        }
        let el = g.to_patch_el("Song", 123.45);
        assert_eq!(el.get("name"), Some("Song"));
        assert_eq!(el.get("tempo"), Some("123.45"));
        let (mut back, errors) = Graph::from_patch_el(&El::parse(&el.to_document()).unwrap(), &c);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(back.conns, g.conns);
        let n = back.node_mut(level).unwrap();
        assert_eq!((n.pos.x, n.pos.y), (40.0, 60.0));
        assert_eq!((n.midi_channel, n.osc_midi.as_str()), (3, "/lvl"));
        assert_eq!((n.ui_x, n.ui_y, n.window_open), (120, 80, true));
        assert!(n.bypassed());
        assert_eq!(n.user_preset, Some((0, "Warm".into())));
        assert!((n.param_value(0) - 0.75).abs() < 1e-6);
    }

    struct FakePlugin {
        params: Vec<String>,
        values: Vec<f32>,
        ins_names: Vec<String>,
        outs_names: Vec<String>,
        programs: i32,
        prog: i32,
        state: Vec<u8>,
        state_ok: bool,
        state_resets_prog: Option<i32>,
        stamp_program_in_state: bool,
        latency: u32,
    }

    impl FakePlugin {
        fn new() -> FakePlugin {
            FakePlugin {
                params: Vec::new(),
                values: Vec::new(),
                ins_names: Vec::new(),
                outs_names: Vec::new(),
                programs: 0,
                prog: 0,
                state: Vec::new(),
                state_ok: true,
                state_resets_prog: None,
                stamp_program_in_state: false,
                latency: 0,
            }
        }
    }

    impl PluginUi for FakePlugin {
        fn name(&self) -> String { "Fake".into() }
        fn num_params(&self) -> i32 { self.params.len() as i32 }
        fn param_name(&self, i: i32) -> String { self.params.get(i as usize).cloned().unwrap_or_default() }
        fn param_value(&self, i: i32) -> f32 { self.values.get(i as usize).copied().unwrap_or(0.0) }
        fn param_text(&self, i: i32) -> String { self.param_value(i).to_string() }
        fn set_param(&mut self, i: i32, v: f32) {
            if let Some(slot) = self.values.get_mut(i as usize) {
                *slot = v;
            }
        }
        fn num_programs(&self) -> i32 { self.programs }
        fn program(&self) -> i32 { self.prog }
        fn set_program(&mut self, i: i32) { self.prog = i; }
        fn select_program_after_state(&mut self, i: i32) { self.prog = i; }
        fn program_name(&self, _: i32) -> String { String::new() }
        fn get_state(&mut self) -> Vec<u8> { self.state.clone() }
        fn set_state(&mut self, data: &[u8]) -> bool {
            if !self.state_ok {
                return false;
            }
            self.state = data.to_vec();
            if self.stamp_program_in_state {
                self.state.push(self.prog as u8);
            }
            if let Some(p) = self.state_resets_prog {
                self.prog = p;
            }
            true
        }
        fn has_editor(&self) -> bool { false }
        fn open_editor(&mut self, _: isize, _: bool, _: bool) -> Result<(), String> { Ok(()) }
        fn editor_open(&self) -> bool { false }
        fn close_editor(&mut self) {}
        fn idle(&mut self) -> bool { false }
        fn latency(&self) -> u32 { self.latency }
        fn input_name(&self, i: i32) -> String { self.ins_names.get(i as usize).cloned().unwrap_or_default() }
        fn output_name(&self, i: i32) -> String { self.outs_names.get(i as usize).cloned().unwrap_or_default() }
    }

    fn plugin_node_with(id: u32, p: FakePlugin, ins: usize, outs: usize, info_name: &str) -> Node {
        Node {
            id,
            kind: NodeKind::Plugin(Box::new(p)),
            info: internal_info(info_name, ins, outs),
            pos: Pos2::ZERO,
            cell: NodeCell::new(id, None),
            ins,
            outs,
            user_name: String::new(),
            user_preset: None,
            midi_channel: 0,
            osc_midi: String::new(),
            ui_x: 0,
            ui_y: 0,
            window_open: false,
        }
    }

    fn missing_node_with(id: u32, state: &str, program: i32, ins: usize, outs: usize) -> Node {
        let mut info = internal_info("Missing", ins, outs);
        info.format = "VST".into();
        info.file = "gone.dll".into();
        Node {
            id,
            kind: NodeKind::Missing { state: state.into(), program },
            info,
            pos: Pos2::ZERO,
            cell: NodeCell::new(id, None),
            ins,
            outs,
            user_name: String::new(),
            user_preset: None,
            midi_channel: 0,
            osc_midi: String::new(),
            ui_x: 0,
            ui_y: 0,
            window_open: false,
        }
    }

    fn process_latency(l: NodeLatency) -> Option<(u32, bool)> {
        match l {
            NodeLatency::Process { samples, generates_audio } => Some((samples, generates_audio)),
            _ => None,
        }
    }

    fn pass_latency(l: NodeLatency) -> Option<bool> {
        match l {
            NodeLatency::PassThrough { generates_audio } => Some(generates_audio),
            _ => None,
        }
    }

    fn silent_latency(l: NodeLatency) -> bool {
        matches!(l, NodeLatency::Silent)
    }

    #[test]
    fn node_queries_and_pins_cover_io_and_processors() {
        let c = ctx();
        let mut g = Graph::new_default(&c);
        let ai = g.nodes.iter().find(|n| n.name() == AUDIO_IN).unwrap().id;
        let ao = g.nodes.iter().find(|n| n.name() == AUDIO_OUT).unwrap().id;
        let mi = g.nodes.iter().find(|n| n.name() == MIDI_IN).unwrap().id;
        let oi = g.nodes.iter().find(|n| n.name() == OSC_IN).unwrap().id;
        let level_id = g.add_builtin(Kind::Level, Pos2::ZERO, &c);

        let ai = g.node(ai).unwrap();
        assert_eq!(ai.name(), AUDIO_IN);
        assert_eq!(ai.title(), AUDIO_IN);
        assert!(matches!(ai.kind, NodeKind::AudioIn));
        assert!(ai.is_io());
        assert!(!ai.param_in());
        assert!(!ai.param_out());
        assert_eq!((ai.in_pins(), ai.out_pins()), (0, 2));
        assert_eq!(ai.in_channel(0), MIDI_PIN);
        assert_eq!((ai.out_channel(0), ai.out_channel(1), ai.out_channel(2)), (0, 1, MIDI_PIN));
        assert_eq!(ai.in_pin(0), None);
        assert_eq!(ai.in_pin(MIDI_PIN), None);
        assert_eq!(ai.out_pin(MIDI_PIN), None);

        let ao = g.node(ao).unwrap();
        assert!(matches!(ao.kind, NodeKind::AudioOut));
        assert!(ao.is_io());
        assert!(!ao.param_in());
        assert!(!ao.param_out());
        assert_eq!((ao.in_pins(), ao.out_pins()), (2, 0));
        assert_eq!((ao.in_channel(0), ao.in_channel(1), ao.in_channel(2)), (0, 1, MIDI_PIN));
        assert_eq!(ao.out_channel(0), MIDI_PIN);
        assert_eq!(ao.in_pin(MIDI_PIN), None);
        assert_eq!(ao.out_pin(0), None);

        let mi = g.node(mi).unwrap();
        assert!(matches!(mi.kind, NodeKind::MidiIn));
        assert!(mi.is_io());
        assert!(!mi.param_in());
        assert!(mi.param_out());
        assert_eq!((mi.in_pins(), mi.out_pins()), (0, 1));
        assert_eq!(mi.out_pin(MIDI_PIN), Some(0));
        assert_eq!(mi.out_pin(0), None);
        assert_eq!(mi.in_pin(MIDI_PIN), None);

        let oi = g.node(oi).unwrap();
        assert!(matches!(oi.kind, NodeKind::OscIn));
        assert!(oi.is_io());
        assert!(!oi.param_in());
        assert!(oi.param_out());
        assert_eq!((oi.in_pins(), oi.out_pins()), (0, 1));
        assert_eq!(oi.out_pin(MIDI_PIN), Some(0));

        let level = g.node(level_id).unwrap();
        assert_eq!(level.name(), "Level");
        assert_eq!(level.title(), "Level");
        assert!(!level.is_io());
        assert!(level.param_in());
        assert!(!level.param_out());
        assert_eq!((level.in_pins(), level.out_pins()), (3, 2));
        assert_eq!((level.in_channel(0), level.in_channel(1), level.in_channel(2)), (0, 1, MIDI_PIN));
        assert_eq!((level.out_channel(0), level.out_channel(1), level.out_channel(2)), (0, 1, MIDI_PIN));
        assert_eq!(level.in_pin(0), Some(0));
        assert_eq!(level.in_pin(1), Some(1));
        assert_eq!(level.in_pin(2), None);
        assert_eq!(level.in_pin(MIDI_PIN), Some(2));
        assert_eq!(level.out_pin(0), Some(0));
        assert_eq!(level.out_pin(1), Some(1));
        assert_eq!(level.out_pin(2), None);
        assert_eq!(level.out_pin(MIDI_PIN), None);

        let level = g.node_mut(level_id).unwrap();
        level.user_name = "Guitar".into();
        assert_eq!(level.title(), "Guitar");
        assert_eq!(level.name(), "Level");
    }

    #[test]
    fn parameters_programs_presets_and_state_follow_the_node_kind() {
        let c = ctx();
        let mut fp = FakePlugin::new();
        fp.params = vec!["Gain".into(), "Tone".into()];
        fp.values = vec![0.25, -0.5];
        fp.programs = 4;
        fp.prog = 2;
        fp.state = vec![1, 2, 3];
        fp.latency = 64;
        let mut p = plugin_node_with(9, fp, 2, 3, "Fake");
        assert_eq!(p.name(), "Fake");
        assert!(!p.is_io());
        assert!(p.param_in());
        assert!(!p.param_out());
        assert_eq!(p.num_params(), 2);
        assert_eq!(p.param_name(0), "Gain");
        assert_eq!(p.param_name(1), "Tone");
        assert_eq!(p.param_name(5), "");
        assert_eq!(p.param_name(-1), "");
        assert_eq!(p.param_value(0), 0.25);
        assert_eq!(p.param_value(1), -0.5);
        assert_eq!(p.param_value(9), 0.0);
        p.set_param(0, 0.75);
        assert_eq!(p.param_value(0), 0.75);
        assert_eq!(p.plugin().unwrap().name(), "Fake");
        p.plugin().unwrap().set_param(1, 0.125);
        assert_eq!(p.param_value(1), 0.125);
        assert_eq!(p.program(), 2);
        p.plugin().unwrap().set_program(1);
        assert_eq!(p.program(), 1);
        assert_eq!(p.user_preset_name(), None);
        p.user_preset = Some((1, "Warm".into()));
        assert_eq!(p.user_preset_name(), Some("Warm"));
        p.plugin().unwrap().set_program(2);
        assert_eq!(p.user_preset_name(), None);
        p.user_preset = Some((2, "Bright".into()));
        assert_eq!(p.user_preset_name(), Some("Bright"));
        assert_eq!(b64_decode(&p.state_b64().unwrap()).unwrap(), vec![1, 2, 3]);
        p.plugin().unwrap().set_state(&[]);
        assert_eq!(p.state_b64(), None);

        let mut m = missing_node_with(42, "3.PIZa", 5, 2, 3);
        assert_eq!(m.name(), "Missing");
        assert!(!m.is_io());
        assert!(m.param_in());
        assert!(!m.param_out());
        assert_eq!(m.num_params(), 0);
        assert_eq!(m.param_name(0), "");
        assert_eq!(m.param_value(0), 0.0);
        m.set_param(0, 1.0);
        assert_eq!(m.param_value(0), 0.0);
        assert_eq!(m.program(), 5);
        assert_eq!(m.state_b64().as_deref(), Some("3.PIZa"));
        assert!(m.plugin().is_none());
        m.kind = NodeKind::Missing { state: String::new(), program: 5 };
        assert_eq!(m.state_b64(), None);

        let mut b = Graph::builtin_node(3, Kind::Level, Pos2::ZERO, &c);
        assert_eq!(b.name(), "Level");
        assert_eq!(b.num_params(), 1);
        assert_eq!(b.param_name(0), "Level");
        assert_eq!(b.param_name(1), "");
        assert_eq!(b.param_name(-1), "");
        assert_eq!(b.param_value(0), 0.5);
        b.set_param(0, 0.75);
        assert!((b.param_value(0) - 0.75).abs() < 1e-6);
        assert_eq!(b.param_value(5), 0.0);
        assert_eq!(b.program(), 0);
        assert!(b.plugin().is_none());
        assert_eq!(b.user_preset_name(), None);
        let level_state = b64_decode(&b.state_b64().unwrap()).unwrap();
        let level_el = xml_from_binary(&level_state).unwrap();
        assert_eq!(level_el.name, "Pedalboard2LevelSettings");
        assert_eq!(level_el.get("level").and_then(|v| v.parse::<f32>().ok()), Some(0.75));

        let mut vu = Graph::builtin_node(4, Kind::VuMeter, Pos2::ZERO, &c);
        assert_eq!(vu.num_params(), 0);
        assert_eq!(vu.state_b64(), None);

        let mut io = Graph::io_node(5, AUDIO_IN, &c, Pos2::ZERO);
        assert_eq!(io.name(), AUDIO_IN);
        assert_eq!(io.num_params(), 0);
        assert_eq!(io.param_name(0), "");
        assert_eq!(io.param_value(0), 0.0);
        assert_eq!(io.program(), 0);
        assert_eq!(io.state_b64(), None);
        assert!(io.plugin().is_none());
    }

    #[test]
    fn latency_reports_plugin_builtin_bypass_and_io() {
        let c = ctx();
        let mut p = plugin_node_with(9, FakePlugin { latency: 64, ..FakePlugin::new() }, 2, 2, "P");
        assert!(!p.bypassed());
        assert_eq!(process_latency(p.latency()), Some((64, false)));
        assert_eq!(pass_latency(p.latency()), None);
        p.info.is_instrument = true;
        assert_eq!(process_latency(p.latency()), Some((64, true)));

        let mut inst0 = FakePlugin::new();
        inst0.latency = 32;
        let p0 = plugin_node_with(10, inst0, 0, 2, "P0");
        assert_eq!(process_latency(p0.latency()), Some((32, true)));

        let bp = plugin_node_with(11, FakePlugin { latency: 128, ..FakePlugin::new() }, 2, 2, "BP");
        bp.set_bypass(true);
        assert!(bp.bypassed());
        assert_eq!(pass_latency(bp.latency()), Some(false));
        assert_eq!(process_latency(bp.latency()), None);
        bp.set_bypass(false);
        assert!(!bp.bypassed());
        assert_eq!(process_latency(bp.latency()), Some((128, false)));

        let mut g = Graph::new_default(&c);
        let level = g.add_builtin(Kind::Level, Pos2::ZERO, &c);
        let looper = g.add_builtin(Kind::Looper, Pos2::ZERO, &c);
        let metro = g.add_builtin(Kind::Metronome, Pos2::ZERO, &c);
        let toggle = g.add_builtin(Kind::OutputToggle, Pos2::ZERO, &c);
        let vu = g.add_builtin(Kind::VuMeter, Pos2::ZERO, &c);
        assert_eq!(pass_latency(g.node(level).unwrap().latency()), Some(false));
        assert_eq!(pass_latency(g.node(looper).unwrap().latency()), Some(true));
        assert_eq!(process_latency(g.node(metro).unwrap().latency()), Some((0, true)));
        assert_eq!(process_latency(g.node(toggle).unwrap().latency()), Some((0, false)));
        assert_eq!(process_latency(g.node(vu).unwrap().latency()), Some((0, false)));
        g.node_mut(looper).unwrap().set_bypass(true);
        assert_eq!(pass_latency(g.node(looper).unwrap().latency()), Some(false));
        for n in g.nodes.iter().filter(|n| n.is_io()) {
            assert!(silent_latency(n.latency()), "{} should be silent", n.name());
        }
        let missing = missing_node_with(30, "", 0, 2, 2);
        assert!(silent_latency(missing.latency()));
    }

    #[test]
    fn pin_names_trim_plugin_labels_and_use_io_fallbacks() {
        let c = ctx();
        let g = Graph::new_default(&c);
        let ao = g.nodes.iter().find(|n| n.name() == AUDIO_OUT).unwrap();
        assert_eq!(ao.in_name(0, false), "Output 1");
        assert_eq!(ao.in_name(1, true), "Output 2");
        assert_eq!(ao.in_name(2, false), "param");
        assert_eq!(ao.out_name(0, false), "param");
        let ai = g.nodes.iter().find(|n| n.name() == AUDIO_IN).unwrap();
        assert_eq!(ai.out_name(0, false), "Input 1");
        assert_eq!(ai.out_name(1, true), "Input 2");
        assert_eq!(ai.out_name(2, false), "param");
        assert_eq!(ai.in_name(0, false), "param");
        let level = g.nodes.iter().find(|n| n.name() == "Level");
        assert!(level.is_none());

        let mut fp = FakePlugin::new();
        fp.ins_names = vec!["  Guitar  ".into(), "\t".into()];
        fp.outs_names = vec![" Amp L ".into(), "".into()];
        let n = plugin_node_with(9, fp, 2, 2, "Named");
        assert_eq!(n.in_name(0, false), "Guitar");
        assert_eq!(n.in_name(1, false), "Input 2");
        assert_eq!(n.out_name(0, false), "Amp L");
        assert_eq!(n.out_name(1, false), "Output 2");
        assert_eq!(n.in_name(0, true), "Input 1");
        assert_eq!(n.out_name(0, true), "Output 1");
        assert_eq!(n.in_name(2, false), "param");
        assert_eq!(n.out_name(2, true), "param");
    }

    #[test]
    fn descriptor_and_node_lookup_cover_all_step_kinds() {
        let c = ctx();
        let mut g = Graph::new_default(&c);
        let ai = g.nodes.iter().find(|n| n.name() == AUDIO_IN).unwrap().id;
        let level = g.add_builtin(Kind::Level, Pos2::ZERO, &c);
        assert!(g.connect(ai, 0, level, 0));
        g.node_mut(level).unwrap().midi_channel = 7;
        g.node_mut(level).unwrap().osc_midi = "/lvl".into();
        g.midi_maps.push(MidiMap { node: level, param: 0, cc: 7, channel: 1, latch: false, lower: 0.0, upper: 1.0 });
        g.osc_maps.push(OscMap { node: level, param: 0, index: 1, address: "/lvl".into() });

        let d = g.desc();
        assert_eq!(d.nodes.len(), g.nodes.len());
        for (nd, n) in d.nodes.iter().zip(&g.nodes) {
            assert!(Arc::ptr_eq(&nd.cell, &n.cell));
            assert_eq!(nd.ins, n.ins);
            assert_eq!(nd.outs, n.outs);
            assert_eq!(nd.midi_channel, n.midi_channel);
            assert_eq!(nd.has_osc_midi, !n.osc_midi.is_empty());
            assert_eq!(nd.osc_midi, crate::engine::osc_hash(&n.osc_midi));
            let kind = match n.kind {
                NodeKind::AudioIn => StepKind::AudioIn,
                NodeKind::AudioOut => StepKind::AudioOut,
                NodeKind::MidiIn => StepKind::MidiIn,
                NodeKind::OscIn => StepKind::OscIn,
                _ => StepKind::Proc,
            };
            assert_eq!(nd.kind, kind);
        }
        assert_eq!(d.conns, g.conns);
        assert_eq!(d.midi_maps, g.midi_maps);
        assert_eq!(d.osc_maps, g.osc_maps);
        assert!(!d.conns.is_empty());

        assert_eq!(g.node(level).map(|n| n.id), Some(level));
        assert!(g.node(999).is_none());
        assert_eq!(g.node_mut(level).map(|n| n.id), Some(level));
        assert!(g.node_mut(999).is_none());
    }

    #[test]
    fn add_builtin_assigns_unique_ids_and_plugin_load_errors_do_not_consume_ids() {
        let c = ctx();
        let mut g = Graph::new_default(&c);
        assert_eq!(g.nodes.iter().map(|n| n.id).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
        let level = g.add_builtin(Kind::Level, pos2(10.0, 20.0), &c);
        let vu = g.add_builtin(Kind::VuMeter, Pos2::ZERO, &c);
        assert_eq!((level, vu), (5, 6));
        let n = g.node(level).unwrap();
        assert_eq!(n.name(), "Level");
        assert_eq!(n.pos, pos2(10.0, 20.0));
        assert_eq!((n.ins, n.outs), (2, 2));
        assert!(matches!(n.kind, NodeKind::Builtin(_)));
        assert!(unsafe { n.cell.processor() }.is_some());
        assert_eq!(g.next_id, 7);

        let before = g.next_id;
        let info = PluginInfo { name: "Absent".into(), format: "VST".into(), file: "definitely-not-here.dll".into(), ..Default::default() };
        assert!(g.add_plugin(&info, Pos2::ZERO, &c).is_err());
        assert_eq!(g.next_id, before);
        assert_eq!(g.nodes.len(), 6);
    }

    #[test]
    fn ensure_io_adds_and_removes_boxes_to_match_toggles() {
        let mut c = ctx();
        c.audio_in = false;
        c.midi_in = false;
        c.osc_in = false;
        let mut g = Graph::new_default(&c);
        assert_eq!(g.nodes.iter().map(|n| (n.id, n.name())).collect::<Vec<_>>(), vec![(1, AUDIO_OUT)]);
        assert!(matches!(g.nodes[0].kind, NodeKind::AudioOut));
        assert_eq!((g.nodes[0].ins, g.nodes[0].outs), (2, 0));
        assert_eq!(g.nodes[0].pos, default_pos(AUDIO_OUT, c.window));
        assert!(g.ensure_io(&c).is_empty());

        c.audio_in = true;
        c.midi_in = true;
        c.osc_in = true;
        assert!(g.ensure_io(&c).is_empty());
        assert_eq!(g.nodes.iter().map(|n| (n.id, n.name())).collect::<Vec<_>>(),
            vec![(1, AUDIO_OUT), (2, AUDIO_IN), (3, MIDI_IN), (4, OSC_IN)]);
        assert!(matches!(g.node(2).unwrap().kind, NodeKind::AudioIn));
        assert!(matches!(g.node(3).unwrap().kind, NodeKind::MidiIn));
        assert!(matches!(g.node(4).unwrap().kind, NodeKind::OscIn));
        assert_eq!((g.node(2).unwrap().ins, g.node(2).unwrap().outs), (0, 2));

        c.audio_in = false;
        c.midi_in = false;
        c.osc_in = false;
        let removed = g.ensure_io(&c);
        assert_eq!(removed.iter().map(|n| n.id).collect::<Vec<_>>(), vec![2, 3, 4]);
        assert!(removed.iter().any(|n| matches!(n.kind, NodeKind::AudioIn)));
        assert!(removed.iter().any(|n| matches!(n.kind, NodeKind::MidiIn)));
        assert!(removed.iter().any(|n| matches!(n.kind, NodeKind::OscIn)));
        assert_eq!(g.nodes.iter().map(|n| (n.id, n.name())).collect::<Vec<_>>(), vec![(1, AUDIO_OUT)]);
        assert!(g.ensure_io(&c).is_empty());

        let c4 = Ctx { dev_ins: 4, dev_outs: 3, audio_in: true, midi_in: false, osc_in: false, ..ctx() };
        let g4 = Graph::new_default(&c4);
        let ai4 = g4.nodes.iter().find(|n| n.name() == AUDIO_IN).unwrap();
        let ao4 = g4.nodes.iter().find(|n| n.name() == AUDIO_OUT).unwrap();
        assert_eq!((ai4.ins, ai4.outs), (0, 4));
        assert_eq!((ao4.ins, ao4.outs), (3, 0));
    }

    #[test]
    fn remove_cleans_only_its_cables_and_mappings() {
        let c = ctx();
        let mut g = Graph::new_default(&c);
        let ao = g.nodes.iter().find(|n| n.name() == AUDIO_OUT).unwrap().id;
        let midi = g.nodes.iter().find(|n| n.name() == MIDI_IN).unwrap().id;
        let l1 = g.add_builtin(Kind::Level, Pos2::ZERO, &c);
        let l2 = g.add_builtin(Kind::Level, Pos2::ZERO, &c);
        assert!(g.connect(midi, MIDI_PIN, l1, MIDI_PIN));
        assert!(g.connect(l1, 0, l2, 0));
        assert!(g.connect(midi, MIDI_PIN, l2, MIDI_PIN));
        assert!(g.connect(l2, 1, ao, 1));
        let mm1 = MidiMap { node: l1, param: 0, cc: 1, channel: 0, latch: false, lower: 0.0, upper: 1.0 };
        let mm2 = MidiMap { node: l2, param: 0, cc: 2, channel: 0, latch: false, lower: 0.0, upper: 1.0 };
        let om1 = OscMap { node: l1, param: 0, index: 0, address: "/one".into() };
        let om2 = OscMap { node: l2, param: 1, index: 0, address: "/two".into() };
        g.midi_maps.extend([mm1, mm2]);
        g.osc_maps.extend([om1, om2.clone()]);

        assert!(g.remove(999).is_none());
        assert_eq!(g.conns.len(), 4);
        assert_eq!((g.midi_maps.len(), g.osc_maps.len()), (2, 2));

        let removed = g.remove(l1).unwrap();
        assert_eq!((removed.id, removed.name()), (l1, "Level"));
        assert!(g.node(l1).is_none());
        assert!(g.node(l2).is_some());
        assert_eq!(g.conns, vec![(midi, MIDI_PIN, l2, MIDI_PIN), (l2, 1, ao, 1)]);
        assert_eq!(g.midi_maps, vec![mm2]);
        assert_eq!(g.osc_maps, vec![om2]);
        assert!(g.midi_from_input(l2));
        assert!(!g.midi_from_input(l1));
        assert!(g.remove(l1).is_none());
        assert_eq!(g.conns, vec![(midi, MIDI_PIN, l2, MIDI_PIN), (l2, 1, ao, 1)]);
        assert_eq!((g.midi_maps.len(), g.osc_maps.len()), (1, 1));
    }

    #[test]
    fn set_device_channels_resizes_io_and_prunes_dangling_cables() {
        let c = ctx();
        let mut g = Graph::new_default(&c);
        let ai = g.nodes.iter().find(|n| n.name() == AUDIO_IN).unwrap().id;
        let ao = g.nodes.iter().find(|n| n.name() == AUDIO_OUT).unwrap().id;
        let l1 = g.add_builtin(Kind::Level, Pos2::ZERO, &c);
        assert!(g.connect(ai, 0, l1, 0));
        assert!(g.connect(ai, 1, l1, 1));
        assert!(g.connect(l1, 0, ao, 0));
        assert!(g.connect(l1, 1, ao, 1));
        g.conns.push((999, 0, l1, 0));
        g.conns.push((l1, 0, 999, 0));

        g.set_device_channels(1, 1);
        let ai_n = g.node(ai).unwrap();
        let ao_n = g.node(ao).unwrap();
        assert_eq!((ai_n.ins, ai_n.outs), (0, 1));
        assert_eq!((ao_n.ins, ao_n.outs), (1, 0));
        assert_eq!(g.conns, vec![(ai, 0, l1, 0), (l1, 0, ao, 0)]);

        g.set_device_channels(3, 4);
        assert_eq!((g.node(ai).unwrap().ins, g.node(ai).unwrap().outs), (0, 3));
        assert_eq!((g.node(ao).unwrap().ins, g.node(ao).unwrap().outs), (4, 0));
        assert_eq!(g.conns, vec![(ai, 0, l1, 0), (l1, 0, ao, 0)]);
    }

    #[test]
    fn connections_reject_self_loops_multi_hop_cycles_and_unknown_nodes() {
        let c = ctx();
        let mut g = Graph::new_default(&c);
        let l1 = g.add_builtin(Kind::Level, Pos2::ZERO, &c);
        let l2 = g.add_builtin(Kind::Level, Pos2::ZERO, &c);
        let l3 = g.add_builtin(Kind::Level, Pos2::ZERO, &c);
        let midi = g.nodes.iter().find(|n| n.name() == MIDI_IN).unwrap().id;
        assert!(!g.connect(l1, 0, l1, 0));
        assert!(!g.connect(999, 0, l1, 0));
        assert!(!g.connect(l1, 0, 999, 0));
        assert!(!g.connect(midi, MIDI_PIN, l1, 0));
        assert!(g.connect(l1, 0, l2, 1));
        assert!(g.connect(l2, 0, l3, 0));
        assert!(!g.connect(l3, 0, l1, 0));
        assert!(g.connect(l1, 1, l3, 1));
        assert!(!g.can_connect(l3, 0, l1, 0));
        assert!(g.can_connect(l1, 0, l2, 1) == false, "existing cable is not connectable twice");
    }

    #[test]
    fn midi_input_cable_detection_and_toggling_keep_other_cables() {
        let c = ctx();
        let mut g = Graph::new_default(&c);
        let midi = g.nodes.iter().find(|n| n.name() == MIDI_IN).unwrap().id;
        let ai = g.nodes.iter().find(|n| n.name() == AUDIO_IN).unwrap().id;
        let osc = g.nodes.iter().find(|n| n.name() == OSC_IN).unwrap().id;
        let target = g.add_builtin(Kind::Level, Pos2::ZERO, &c);
        let other = g.add_builtin(Kind::Level, Pos2::ZERO, &c);
        assert!(!g.midi_from_input(target));
        assert!(g.connect(midi, MIDI_PIN, other, MIDI_PIN));
        assert!(!g.midi_from_input(target));
        assert!(g.midi_from_input(other));
        assert!(g.connect(osc, MIDI_PIN, target, MIDI_PIN));
        assert!(g.connect(ai, 0, target, 0));

        g.set_midi_from_input(target, true);
        assert!(g.midi_from_input(target));
        g.set_midi_from_input(target, true);
        assert_eq!(g.conns.iter().filter(|c| **c == (midi, MIDI_PIN, target, MIDI_PIN)).count(), 1);
        g.set_midi_from_input(target, false);
        assert!(!g.midi_from_input(target));
        assert!(g.midi_from_input(other));
        assert!(g.conns.contains(&(midi, MIDI_PIN, other, MIDI_PIN)));
        assert!(g.conns.contains(&(osc, MIDI_PIN, target, MIDI_PIN)));
        assert!(g.conns.contains(&(ai, 0, target, 0)));
        assert!(!g.conns.iter().any(|c| *c == (midi, MIDI_PIN, target, MIDI_PIN)));
        assert_eq!(g.conns.len(), 3);

        let c_no_midi = Ctx { midi_in: false, ..ctx() };
        let mut g2 = Graph::new_default(&c_no_midi);
        let l = g2.add_builtin(Kind::Level, Pos2::ZERO, &c_no_midi);
        assert!(!g2.midi_from_input(l));
        g2.set_midi_from_input(l, true);
        assert!(!g2.midi_from_input(l));
        assert!(g2.conns.is_empty());
    }

    #[test]
    fn info_serialization_and_parsing_preserve_plugin_fields() {
        let info = PluginInfo {
            name: "Comp".into(),
            format: "VST3".into(),
            category: "Dynamics".into(),
            manufacturer: "Acme".into(),
            version: "2.5".into(),
            file: "C:/Plugins/comp.vst3".into(),
            uid: "1234".into(),
            is_instrument: true,
            num_inputs: 3,
            num_outputs: 5,
        };
        let el = info_el(&info);
        assert_eq!(el.name, "PLUGIN");
        for (k, v) in [
            ("name", "Comp"),
            ("descriptiveName", "Comp"),
            ("format", "VST3"),
            ("category", "Dynamics"),
            ("manufacturer", "Acme"),
            ("version", "2.5"),
            ("file", "C:/Plugins/comp.vst3"),
            ("uid", "1234"),
            ("isInstrument", "1"),
            ("fileTime", "0"),
            ("numInputs", "3"),
            ("numOutputs", "5"),
        ] {
            assert_eq!(el.get(k), Some(v), "{k}");
        }
        assert_eq!(info_from(&el), info);
        assert_eq!(info_from(&El::new("PLUGIN")), PluginInfo::default());
        let clamped = info_from(&El::new("PLUGIN").attr("numInputs", "-2").attr("numOutputs", "-5").attr("isInstrument", "true"));
        assert_eq!((clamped.num_inputs, clamped.num_outputs), (0, 0));
        assert!(clamped.is_instrument);

        let internal = internal_info("Level", 2, 3);
        assert_eq!(internal.name, "Level");
        assert_eq!(internal.format, "Internal");
        assert_eq!(internal.manufacturer, "Internal");
        assert_eq!(internal.version, "1.00");
        assert_eq!((internal.num_inputs, internal.num_outputs), (2, 3));
        assert!(!internal.is_instrument);
        assert!(internal.category.is_empty() && internal.file.is_empty() && internal.uid.is_empty());
    }

    #[test]
    fn restore_patch_state_handles_builtin_io_missing_and_corrupt_data() {
        let c = ctx();
        let mut b = Graph::builtin_node(3, Kind::Level, Pos2::ZERO, &c);
        assert!(b.restore_patch_state("", -1));
        let state = El::new("Pedalboard2LevelSettings").attr("level", "0.75");
        let good = b64_encode(&xml_to_binary(&state));
        assert!(b.restore_patch_state(&format!("  {good}\n"), -1));
        assert!((b.param_value(0) - 0.75).abs() < 1e-6);
        assert!(!b.restore_patch_state("garbage", -1));
        assert!(!b.restore_patch_state(&b64_encode(b"not xml"), -1));
        assert!(b.restore_patch_state(&b64_encode(&[]), -1));

        let mut io = Graph::io_node(4, AUDIO_IN, &c, Pos2::ZERO);
        assert!(io.restore_patch_state("not-a-state", 3));
        assert!(io.restore_patch_state("", 0));
        let mut missing = missing_node_with(5, "saved", 7, 2, 2);
        assert!(missing.restore_patch_state("not-a-state", 7));
        assert!(missing.restore_patch_state("", -1));
    }

    #[test]
    fn restore_patch_state_selects_program_for_fake_plugin() {
        let data = b64_encode(&[7]);
        let mut fp = FakePlugin::new();
        fp.programs = 4;
        fp.prog = 0;
        fp.state_resets_prog = Some(0);
        let mut n = plugin_node_with(9, fp, 2, 2, "Fake");
        assert!(n.restore_patch_state(&data, 2));
        assert_eq!(n.program(), 2);

        let mut fp = FakePlugin::new();
        fp.programs = 4;
        fp.prog = 0;
        fp.stamp_program_in_state = true;
        let mut n = plugin_node_with(9, fp, 2, 2, "Fake");
        assert!(n.restore_patch_state(&data, 2));
        assert_eq!(n.program(), 2);
        assert_eq!(b64_decode(&n.state_b64().unwrap()).unwrap(), vec![7, 2]);

        let mut fp = FakePlugin::new();
        fp.programs = 2;
        fp.prog = 0;
        let mut n = plugin_node_with(9, fp, 2, 2, "Fake");
        assert!(n.restore_patch_state(&data, 5));
        assert_eq!(n.program(), 0);

        let mut fp = FakePlugin::new();
        fp.state_ok = false;
        let mut n = plugin_node_with(9, fp, 2, 2, "Fake");
        assert!(!n.restore_patch_state(&data, 0));

        let fp = FakePlugin::new();
        let mut n = plugin_node_with(9, fp, 2, 2, "Fake");
        assert!(n.restore_patch_state(&data, 0));
    }

    #[test]
    fn patch_positions_scale_legacy_fractional_coordinates() {
        let patch = El::parse(
            r#"<Patch><FILTERGRAPH>
            <FILTER uid="1" x="0.5" y="0.25"><PLUGIN format="Internal" name="Level"/></FILTER>
            <FILTER uid="2" x="0.0" y="0.5"><PLUGIN format="Internal" name="Level"/></FILTER>
            <FILTER uid="3" x="0.5" y="0.0"><PLUGIN format="Internal" name="Level"/></FILTER>
            <FILTER uid="4" x="1.0" y="1.0"><PLUGIN format="Internal" name="Level"/></FILTER>
            <FILTER uid="5" x="0.5" y="2.0"><PLUGIN format="Internal" name="Level"/></FILTER>
            <FILTER uid="6" x="2.0" y="0.5"><PLUGIN format="Internal" name="Level"/></FILTER>
            <FILTER uid="7"><PLUGIN format="Internal" name="Level"/></FILTER>
            </FILTERGRAPH></Patch>"#,
        ).unwrap();
        let c = Ctx { audio_in: false, midi_in: false, osc_in: false, window: Vec2::new(1024.0, 580.0), ..ctx() };
        let (g, errors) = Graph::from_patch_el(&patch, &c);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(g.node(1).unwrap().pos, pos2(512.0, 145.0));
        assert_eq!(g.node(2).unwrap().pos, pos2(0.0, 290.0));
        assert_eq!(g.node(3).unwrap().pos, pos2(512.0, 0.0));
        assert_eq!(g.node(4).unwrap().pos, pos2(1.0, 1.0));
        assert_eq!(g.node(5).unwrap().pos, pos2(0.5, 2.0));
        assert_eq!(g.node(6).unwrap().pos, pos2(2.0, 0.5));
        assert_eq!(g.node(7).unwrap().pos, pos2(10.0, 10.0));
    }

    #[test]
    fn patch_serialization_writes_filter_maps_and_names() {
        let c = ctx();
        let mut g = Graph::new_default(&c);
        let ai = g.nodes.iter().find(|n| n.name() == AUDIO_IN).unwrap().id;
        let ao = g.nodes.iter().find(|n| n.name() == AUDIO_OUT).unwrap().id;
        let level = g.add_builtin(Kind::Level, pos2(40.0, 61.0), &c);
        assert!(g.connect(ai, 0, level, 0));
        assert!(g.connect(level, 1, ao, 1));
        g.midi_maps.push(MidiMap { node: level, param: 1, cc: 74, channel: 2, latch: true, lower: 0.25, upper: 0.75 });
        g.osc_maps.push(OscMap { node: 9, param: 2, index: 1, address: "/gain".into() });
        {
            let n = g.node_mut(ai).unwrap();
            n.ui_x = 7;
            n.ui_y = -8;
            n.window_open = true;
            n.midi_channel = 9;
            n.osc_midi = "/ignored".into();
            n.user_name = "In".into();
        }
        {
            let n = g.node_mut(ao).unwrap();
            n.user_name = "Out".into();
        }
        {
            let n = g.node_mut(level).unwrap();
            n.ui_x = 120;
            n.ui_y = -5;
            n.window_open = true;
            n.midi_channel = 16;
            n.osc_midi = "/drive".into();
            n.user_preset = Some((0, "Warm".into()));
            n.set_bypass(true);
            n.set_param(0, 0.75);
            n.user_name = "Drive".into();
        }
        let mut fp = FakePlugin::new();
        fp.params = vec!["Gain".into()];
        fp.values = vec![0.5];
        fp.programs = 4;
        fp.prog = 3;
        fp.state = vec![1, 2, 3];
        let mut plug = plugin_node_with(9, fp, 2, 2, "Fake");
        plug.info.format = "VST3".into();
        plug.info.category = "Cat".into();
        plug.info.manufacturer = "Maker".into();
        plug.info.version = "1.2".into();
        plug.info.file = "x.dll".into();
        plug.info.uid = "u1".into();
        plug.info.is_instrument = true;
        plug.pos = pos2(100.0, 200.0);
        plug.midi_channel = 2;
        plug.user_preset = Some((3, "Bright".into()));
        g.nodes.push(plug);
        let mut missing = missing_node_with(10, "3.PIZa", 6, 2, 2);
        missing.user_preset = Some((6, "Archived".into()));
        missing.midi_channel = 4;
        missing.osc_midi = "/miss".into();
        g.nodes.push(missing);
        assert!(g.connect(ai, 1, 9, 1));

        let el = g.to_patch_el("Song", 123.456);
        assert_eq!(el.get("name"), Some("Song"));
        assert_eq!(el.get("tempo"), Some("123.46"));
        let fg = el.child("FILTERGRAPH").unwrap();
        let filter = |id: u32| fg.named("FILTER").find(|f| f.get_i("uid", -1) == id as i64).unwrap();

        let f1 = filter(ai);
        assert_eq!((f1.get_f("x", 0.0), f1.get_f("y", 0.0)), (10.0, 10.0));
        assert_eq!((f1.get_i("uiLastX", 0), f1.get_i("uiLastY", 0)), (7, -8));
        assert!(f1.get_b("windowOpen", false));
        assert_eq!(f1.get("MIDIChannel"), None);
        assert_eq!(f1.get("oscMIDIAddress"), None);
        assert_eq!(f1.get("userPreset"), None);
        assert_eq!(f1.get("bypass"), None);
        assert_eq!(f1.get("program"), Some("0"));

        let f5 = filter(level);
        assert_eq!((f5.get_f("x", 0.0), f5.get_f("y", 0.0)), (40.0, 61.0));
        assert_eq!((f5.get_i("uiLastX", 0), f5.get_i("uiLastY", 0)), (120, -5));
        assert!(f5.get_b("windowOpen", false));
        assert_eq!(f5.get("MIDIChannel"), Some("16"));
        assert_eq!(f5.get("oscMIDIAddress"), Some("/drive"));
        assert_eq!(f5.get("program"), Some("0"));
        assert_eq!(f5.get("userPreset"), Some("Warm"));
        assert_eq!(f5.get("bypass"), Some("1"));
        let p5 = f5.child("PLUGIN").unwrap();
        assert_eq!(p5.get("name"), Some("Level"));
        assert_eq!(p5.get("format"), Some("Internal"));
        assert_eq!((p5.get_i("numInputs", -1), p5.get_i("numOutputs", -1)), (2, 2));
        let state5 = xml_from_binary(&b64_decode(&f5.child("STATE").unwrap().text).unwrap()).unwrap();
        assert_eq!(state5.name, "Pedalboard2LevelSettings");
        assert_eq!(state5.get("level").and_then(|v| v.parse::<f32>().ok()), Some(0.75));

        let f9 = filter(9);
        assert_eq!(f9.get("program"), Some("3"));
        assert_eq!(f9.get("userPreset"), Some("Bright"));
        assert_eq!(f9.get("MIDIChannel"), Some("2"));
        assert_eq!(f9.get("oscMIDIAddress"), None);
        assert_eq!(f9.get("bypass"), None);
        assert_eq!(f9.child("STATE").unwrap().text, b64_encode(&[1, 2, 3]));
        let p9 = f9.child("PLUGIN").unwrap();
        assert_eq!(p9.get("name"), Some("Fake"));
        assert_eq!(p9.get("format"), Some("VST3"));
        assert_eq!(p9.get("category"), Some("Cat"));
        assert_eq!(p9.get("manufacturer"), Some("Maker"));
        assert_eq!(p9.get("version"), Some("1.2"));
        assert_eq!(p9.get("file"), Some("x.dll"));
        assert_eq!(p9.get("uid"), Some("u1"));
        assert_eq!(p9.get("isInstrument"), Some("1"));

        let f10 = filter(10);
        assert_eq!(f10.get("program"), Some("6"));
        assert_eq!(f10.get("userPreset"), Some("Archived"));
        assert_eq!(f10.get("MIDIChannel"), Some("4"));
        assert_eq!(f10.get("oscMIDIAddress"), Some("/miss"));
        assert_eq!(f10.child("STATE").unwrap().text, "3.PIZa");

        let conns: Vec<_> = fg.named("CONNECTION").collect();
        assert_eq!(conns.len(), 3);
        for (c, expected) in conns.iter().zip([(ai, 0, level, 0), (level, 1, ao, 1), (ai, 1, 9, 1)]) {
            assert_eq!(
                (c.get_i("srcFilter", -1), c.get_i("srcChannel", -1), c.get_i("dstFilter", -1), c.get_i("dstChannel", -1)),
                (expected.0 as i64, expected.1 as i64, expected.2 as i64, expected.3 as i64)
            );
        }

        let maps = el.child("Mappings").unwrap();
        let midi: Vec<_> = maps.named("MidiMapping").collect();
        assert_eq!(midi.len(), 1);
        assert_eq!(
            (midi[0].get("pluginId"), midi[0].get("parameterIndex"), midi[0].get("cc"), midi[0].get("latch"), midi[0].get("channel"), midi[0].get("lowerBound"), midi[0].get("upperBound")),
            (Some("5"), Some("1"), Some("74"), Some("1"), Some("2"), Some("0.25"), Some("0.75"))
        );
        let osc: Vec<_> = maps.named("OscMapping").collect();
        assert_eq!(osc.len(), 1);
        assert_eq!(
            (osc[0].get("pluginId"), osc[0].get("parameter"), osc[0].get("address"), osc[0].get("parameterIndex")),
            (Some("9"), Some("2"), Some("/gain"), Some("1"))
        );

        let names: Vec<_> = el.child("UserNames").unwrap().named("Name").collect();
        assert_eq!(names.len(), 3);
        for (id, name) in [(ai, "In"), (ao, "Out"), (level, "Drive")] {
            assert!(names.iter().any(|n| n.get_i("id", -1) == id as i64 && n.get("val") == Some(name)), "missing name for {id}");
        }
    }

    #[test]
    fn from_patch_restores_missing_plugins_names_and_reports_errors() {
        let patch = El::parse(
            r#"<Patch>
            <FILTERGRAPH>
              <FILTER uid="1"><PLUGIN format="Internal" name="Audio Input"/></FILTER>
              <FILTER uid="9" program="6" userPreset="Warm" MIDIChannel="20" oscMIDIAddress=" /miss " uiLastX="12" uiLastY="-3" windowOpen="true" bypass="1" x="100" y="200">
                <PLUGIN name="Gone" format="VST" file="nowhere.dll" manufacturer="Maker" version="1.2" uid="abcd" isInstrument="true" numInputs="3" numOutputs="4"/>
                <STATE> saved-state </STATE>
              </FILTER>
              <FILTER uid="10">
                <PLUGIN name="GoneNoProg" format="VST" file="missing.dll"/>
              </FILTER>
              <FILTER uid="11" program="3000000000">
                <PLUGIN name="GoneHuge" format="VST" file="missing2.dll"/>
              </FILTER>
              <FILTER uid="12"><PLUGIN name="Mystery" format="Internal"/></FILTER>
              <FILTER uid="13" userPreset="Bad"><PLUGIN name="Level" format="Internal"/><STATE>not-a-state</STATE></FILTER>
              <FILTER uid="14" x="1000" y="2000"><PLUGIN name="Level" format="Internal"/></FILTER>
            </FILTERGRAPH>
            <UserNames>
              <Name id="14" val="  Guitar  "/>
              <Name id="999" val="Ghost"/>
              <Name id="-1" val="Neg"/>
              <Name val="NoId"/>
            </UserNames>
            </Patch>"#,
        ).unwrap();
        let c = Ctx { audio_in: true, midi_in: false, osc_in: false, ..ctx() };
        let (mut g, errors) = Graph::from_patch_el(&patch, &c);
        let expected_errors = vec![
            "Gone: Could not locate file: nowhere.dll".to_string(),
            "GoneNoProg: Could not locate file: missing.dll".to_string(),
            "GoneHuge: Could not locate file: missing2.dll".to_string(),
            "Unknown built-in processor: Mystery".to_string(),
            "Level could not restore its saved settings.".to_string(),
        ];
        assert_eq!(errors, expected_errors);

        let n9 = g.node_mut(9).expect("missing plugin placeholder");
        assert!(matches!(&n9.kind, NodeKind::Missing { state, program } if state == "saved-state" && *program == 6));
        assert_eq!(n9.name(), "Gone");
        assert_eq!(n9.info.format, "VST");
        assert_eq!(n9.info.file, "nowhere.dll");
        assert_eq!(n9.info.manufacturer, "Maker");
        assert_eq!(n9.info.version, "1.2");
        assert_eq!(n9.info.uid, "abcd");
        assert!(n9.info.is_instrument);
        assert_eq!((n9.info.num_inputs, n9.info.num_outputs), (3, 4));
        assert_eq!((n9.ins, n9.outs), (3, 4));
        assert_eq!(n9.program(), 6);
        assert_eq!(n9.state_b64().as_deref(), Some("saved-state"));
        assert_eq!(n9.user_preset_name(), Some("Warm"));
        assert_eq!(n9.midi_channel, 16);
        assert_eq!(n9.osc_midi, "/miss");
        assert_eq!((n9.ui_x, n9.ui_y, n9.window_open), (12, -3, true));
        assert!(n9.bypassed());
        assert_eq!((n9.pos.x, n9.pos.y), (100.0, 200.0));
        assert!(n9.param_in());
        assert_eq!((n9.in_pins(), n9.out_pins()), (4, 4));
        assert_eq!(pass_latency(n9.latency()), Some(false));

        let n10 = g.node_mut(10).unwrap();
        assert_eq!(n10.program(), -1);
        assert_eq!(n10.state_b64(), None);
        assert!(!n10.bypassed());
        assert_eq!(n10.user_preset_name(), None);
        assert_eq!(g.node(11).unwrap().program(), -1);
        assert!(g.node(12).is_none());
        let n13 = g.node_mut(13).unwrap();
        assert_eq!(n13.user_preset, None);
        assert_eq!(n13.user_preset_name(), None);
        assert_eq!(g.node(14).unwrap().title(), "Guitar");
        assert_eq!(g.node(14).unwrap().name(), "Level");
        assert_eq!(g.node(1).unwrap().title(), AUDIO_IN);
        assert_eq!(g.node(1).unwrap().user_name, "");
        for n in g.nodes.iter().filter(|n| n.id != 14) {
            assert!(n.user_name.is_empty(), "node {} was renamed", n.id);
        }

        let el = g.to_patch_el("P", 120.0);
        let fg = el.child("FILTERGRAPH").unwrap();
        let filter = |id: u32| fg.named("FILTER").find(|f| f.get_i("uid", -1) == id as i64).unwrap();
        assert_eq!(filter(9).get("program"), Some("6"));
        assert_eq!(filter(9).get("userPreset"), Some("Warm"));
        assert_eq!(filter(9).get("MIDIChannel"), Some("16"));
        assert_eq!(filter(9).get("oscMIDIAddress"), Some("/miss"));
        assert_eq!(filter(9).get("bypass"), Some("1"));
        assert_eq!(filter(9).child("STATE").unwrap().text, "saved-state");
        assert_eq!(filter(10).get("program"), Some("-1"));
        assert!(filter(10).child("STATE").is_none());
        assert_eq!(filter(11).get("program"), Some("-1"));
        assert_eq!(filter(13).get("userPreset"), None);
    }

    #[test]
    fn from_patch_handles_ctx_io_toggles_and_duplicate_filters() {
        let all = |fg: El| El::new("Patch").with_child(fg);
        let mut fg = El::new("FILTERGRAPH");
        for (uid, name) in [(10, AUDIO_IN), (11, AUDIO_OUT), (12, MIDI_IN), (13, OSC_IN)] {
            let plugin = El::new("PLUGIN").attr("format", "Internal").attr("name", name).attr("numInputs", 2).attr("numOutputs", 2);
            fg = fg.with_child(El::new("FILTER").attr("uid", uid).with_child(plugin));
        }
        let patch = all(fg);
        let (g, errors) = Graph::from_patch_el(&patch, &ctx());
        assert!(errors.is_empty());
        assert_eq!(g.nodes.len(), 4);
        assert!(matches!(g.node(10).unwrap().kind, NodeKind::AudioIn));
        assert!(matches!(g.node(11).unwrap().kind, NodeKind::AudioOut));
        assert!(matches!(g.node(12).unwrap().kind, NodeKind::MidiIn));
        assert!(matches!(g.node(13).unwrap().kind, NodeKind::OscIn));
        assert_eq!((g.node(10).unwrap().ins, g.node(10).unwrap().outs), (0, 2));
        assert_eq!((g.node(11).unwrap().ins, g.node(11).unwrap().outs), (2, 0));

        let c_off = Ctx { audio_in: false, midi_in: false, osc_in: false, ..ctx() };
        let (g_off, errors) = Graph::from_patch_el(&patch, &c_off);
        assert!(errors.is_empty());
        assert_eq!(g_off.nodes.len(), 1);
        assert_eq!((g_off.nodes[0].id, g_off.nodes[0].name()), (11, AUDIO_OUT));
        assert!(matches!(g_off.nodes[0].kind, NodeKind::AudioOut));

        let mut dup = El::new("FILTERGRAPH");
        for uid in [10, 20] {
            let plugin = El::new("PLUGIN").attr("format", "Internal").attr("name", AUDIO_IN);
            dup = dup.with_child(El::new("FILTER").attr("uid", uid).with_child(plugin));
        }
        let c_audio_only = Ctx { audio_in: true, midi_in: false, osc_in: false, ..ctx() };
        let (g_dup, errors) = Graph::from_patch_el(&all(dup), &c_audio_only);
        assert!(errors.is_empty());
        assert_eq!(g_dup.nodes.iter().filter(|n| matches!(n.kind, NodeKind::AudioIn)).count(), 1);
        assert!(g_dup.node(10).is_some());
        assert!(g_dup.node(20).is_none());
        assert!(g_dup.nodes.iter().any(|n| matches!(n.kind, NodeKind::AudioOut)));
    }

    #[test]
    fn from_patch_rewires_midi_interceptor_and_uses_connection_defaults() {
        let patch = El::parse(
            r#"<Patch>
            <FILTERGRAPH>
              <FILTER uid="1"><PLUGIN format="Internal" name="Audio Input"/></FILTER>
              <FILTER uid="2"><PLUGIN format="Internal" name="Audio Output"/></FILTER>
              <FILTER uid="30"><PLUGIN format="Internal" name="Midi Input"/></FILTER>
              <FILTER uid="40"><PLUGIN format="Internal" name="OSC Input"/></FILTER>
              <FILTER uid="7"><PLUGIN format="Internal" name="Level"/></FILTER>
              <FILTER uid="20"><PLUGIN format="Internal" name="Midi Interceptor"/></FILTER>
              <CONNECTION srcFilter="20" srcChannel="4096" dstFilter="7" dstChannel="4096"/>
              <CONNECTION srcFilter="1" dstFilter="7"/>
              <CONNECTION srcFilter="7" srcChannel="1" dstFilter="2" dstChannel="1"/>
            </FILTERGRAPH>
            </Patch>"#,
        ).unwrap();
        let (g, errors) = Graph::from_patch_el(&patch, &ctx());
        assert!(errors.is_empty());
        assert!(g.conns.contains(&(30, MIDI_PIN, 7, MIDI_PIN)));
        assert!(g.conns.contains(&(1, 0, 7, 0)));
        assert!(g.conns.contains(&(7, 1, 2, 1)));
        assert!(g.conns.iter().all(|c| c.0 != 20 && c.2 != 20));
        assert_eq!(g.conns.iter().filter(|c| **c == (1, 0, 7, 0)).count(), 1);
    }

    #[test]
    fn from_patch_handles_missing_filtergraph_unknown_builtins_and_builtin_state() {
        let (g, errors) = Graph::from_patch_el(&El::new("Patch"), &ctx());
        assert!(errors.is_empty());
        assert_eq!(g.nodes.iter().map(|n| n.name()).collect::<Vec<_>>(), [AUDIO_IN, AUDIO_OUT, MIDI_IN, OSC_IN]);
        assert_eq!(g.next_id, 5);
        assert!(unsafe { g.nodes[0].cell.processor() }.is_none());
        let c_off = Ctx { audio_in: false, midi_in: false, osc_in: false, ..ctx() };
        let (g_off, errors) = Graph::from_patch_el(&El::new("Patch"), &c_off);
        assert!(errors.is_empty());
        assert_eq!(g_off.nodes.iter().map(|n| n.name()).collect::<Vec<_>>(), [AUDIO_OUT]);

        let unknown = El::parse(r#"<Patch><FILTERGRAPH><FILTER uid="5"><PLUGIN format="Internal" name="Mystery"/></FILTER></FILTERGRAPH></Patch>"#).unwrap();
        let (gu, errors) = Graph::from_patch_el(&unknown, &ctx());
        assert_eq!(errors, vec!["Unknown built-in processor: Mystery".to_string()]);
        assert!(gu.node(5).is_none());

        let level_state = b64_encode(&xml_to_binary(&El::new("Pedalboard2LevelSettings").attr("level", "0.8")));
        let patch_text = format!(
            r#"<Patch><FILTERGRAPH>
            <FILTER uid="7" userPreset="Warm"><PLUGIN format="Internal" name="Level"/><STATE>  {level_state}  </STATE></FILTER>
            <FILTER uid="1"><PLUGIN format="Internal" name="Audio Input"/><STATE>garbage</STATE></FILTER>
            <FILTER uid="9"><PLUGIN format="Internal" name="Level"/><STATE>garbage</STATE></FILTER>
            <FILTER uid="10"><PLUGIN format="Internal" name="Level"/><STATE>{}</STATE></FILTER>
            <FILTER uid="11"><PLUGIN format="Internal" name="Level"/><STATE>0.</STATE></FILTER>
            </FILTERGRAPH></Patch>"#,
            b64_encode(b"not xml")
        );
        let patch = El::parse(&patch_text).unwrap();
        let c = Ctx { audio_in: true, midi_in: false, osc_in: false, ..ctx() };
        let (g, errors) = Graph::from_patch_el(&patch, &c);
        assert_eq!(errors, vec!["Level could not restore its saved settings.".to_string(), "Level could not restore its saved settings.".to_string()]);
        assert!((g.node(7).unwrap().param_value(0) - 0.8).abs() < 1e-6);
        assert_eq!(g.node(7).unwrap().user_preset_name(), Some("Warm"));
        assert!(matches!(g.node(1).unwrap().kind, NodeKind::AudioIn));
        for id in [9, 10, 11] {
            assert!((g.node(id).unwrap().param_value(0) - 0.5).abs() < 1e-6, "node {id}");
        }
    }
}
