//! The main window: patches and files, the audio device, and carrying out what the pedalboard,
//! the menus, the bars and incoming MIDI/OSC ask for.

use crate::bars::MenuState;
use crate::app_mappings::{self, Mappings};
use crate::colours::{self, Scheme};
use crate::dialogs::Dialogs;
use crate::engine::latency::{LatencyReading, LatencyRoutes, NodeLatency};
use crate::engine::{Engine, Plan};
use crate::field::{Action, Field};
use crate::graph::{Ctx, Graph, NodeKind};
use crate::pdl::El;
use crate::settings::{self, AppCommand, AudioConfig, Settings};
use crate::tempo::TapTempo;
use crate::watchdog::{self, Stage};
use crate::{midi, osc};
use egui::*;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub mod file_drop;

pub const TITLE: &str = "Pedalboard Host";
pub const UNTITLED: &str = "<untitled>";
const MENU_H: f32 = 24.0;
const BAR_H: f32 = 40.0;
const LATENCY_REFRESH: Duration = Duration::from_millis(250);
const LOG_LINES: usize = 2000;
/// How often the window draws while audio runs, for the meters and the CPU display; the app
/// keeps the same pace while its window is in the tray.
pub const LIVE_FRAME: Duration = Duration::from_millis(33);
/// A driver's reset request restarts the device this long after the last request (0x1400a7920).
const RESET_DELAY: Duration = Duration::from_millis(500);
/// At most this many automatic restarts within RESTART_SPAN (rebuild guard against a driver
/// that asks again after every restart).
const MAX_RESTARTS: usize = 4;
const RESTART_SPAN: Duration = Duration::from_secs(15);

/// What to do about a driver's restart requests this frame.
#[derive(Debug, PartialEq)]
enum Restart {
    No,
    After(Duration),
    Now,
    /// Too many restarts lately; `first` the first time since the device was opened by hand.
    HeldBack { first: bool },
}

/// Like the original's resetRequest timer (0x1400a7920 / 0x1400a5bb0), a request restarts the
/// device half a second after the last one; unlike it, never more than MAX_RESTARTS times
/// within RESTART_SPAN, so a driver that asks again after every restart can't take the
/// window over.
#[derive(Default)]
struct Restarts {
    due: Option<Instant>,
    done: Vec<Instant>,
    told: bool,
}

impl Restarts {
    fn poll(&mut self, now: Instant, asked: bool) -> Restart {
        if asked {
            self.due = Some(now + RESET_DELAY);
        }
        let Some(due) = self.due else { return Restart::No };
        if now < due {
            return Restart::After(due - now);
        }
        self.due = None;
        self.done.retain(|t| now.duration_since(*t) < RESTART_SPAN);
        if self.done.len() >= MAX_RESTARTS {
            let first = !self.told;
            self.told = true;
            return Restart::HeldBack { first };
        }
        self.done.push(now);
        Restart::Now
    }
}

pub struct Patch {
    pub name: String,
    pub tempo: f64,
    pub el: Option<El>,
}

impl Patch {
    pub fn untitled(tempo: f64) -> Patch {
        Patch { name: UNTITLED.into(), tempo, el: None }
    }

    /// The patch as a .pdl file holds it: a `Patch` element with its name and tempo around its
    /// stored boxes (none yet for a new patch).
    pub fn to_el(&self) -> El {
        let mut e = self.el.clone().unwrap_or_else(|| El::new("Patch"));
        e.name = "Patch".into();
        e.set("name", &self.name);
        e.set("tempo", format!("{:.2}", self.tempo));
        e
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Cmd {
    New,
    Open,
    /// Opens the patch file let go over the main window (`App::dropped_patch`).
    OpenDropped,
    Save,
    SaveAs,
    SaveAsDefault,
    ResetDefault,
    Exit,
    Quit,
    DeleteConnections,
    OrganisePatches,
    UserPresets,
    MiscSettings,
    AudioSettings,
    PluginList,
    ColourSchemes,
    AppMappings,
    Documentation,
    EventLog,
    About,
    PrevPatch,
    NextPatch,
    SelectPatch(usize),
    NewPatch,
    PlayPause,
    Rtz,
    TapTempo,
    TimedTap(Instant),
}

impl From<AppCommand> for Cmd {
    fn from(c: AppCommand) -> Cmd {
        match c {
            AppCommand::NextPatch => Cmd::NextPatch,
            AppCommand::PreviousPatch => Cmd::PrevPatch,
            AppCommand::PlayPause => Cmd::PlayPause,
            AppCommand::ReturnToZero => Cmd::Rtz,
            AppCommand::TapTempo => Cmd::TapTempo,
        }
    }
}

/// What the MIDI and OSC threads pass to the window (they feed the audio thread directly).
pub enum Incoming {
    Midi(Vec<u8>, Instant),
    Osc { address: String, tags: String, args: Vec<osc::Arg>, received: Instant },
    Shortcut(Cmd),
    CapturedKey(String),
}

pub struct App {
    pub mappings: Mappings,
    pub osc_addresses: std::collections::BTreeSet<String>,
    pub settings: Settings,
    pub scheme: Scheme,
    pub engine: Engine,
    pub graph: Graph,
    latency_routes: LatencyRoutes,
    next_latency_refresh: Instant,
    pub latency_text: String,
    pub latency: LatencyReading,
    pub field: Field,
    pub patches: Vec<Patch>,
    pub current: usize,
    pub file: Option<PathBuf>,
    pub dirty: bool,
    pub tap: TapTempo,
    pub tempo_text: String,
    pub menu: MenuState,
    pub combo_open: bool,
    /// Where the patch list was last drawn; the program change notice points at it.
    pub patch_combo: Rect,
    /// A program number past the last patch, and when it arrived.
    pub pc_notice: Option<(u8, f64)>,
    pub pending: Vec<Cmd>,
    pub dlg: Dialogs,
    /// Each box's presets bar and what it kept of the programs presets were loaded over.
    pub preset_bars: std::collections::HashMap<u32, crate::presets::BarSlot>,
    pub log: VecDeque<String>,
    pub tx: mpsc::Sender<Incoming>,
    rx: mpsc::Receiver<Incoming>,
    pub midi: midi::Inputs,
    pub osc: Option<osc::Server>,
    pub hwnd: isize,
    pub egui_ctx: Context,
    pub shot: Option<PathBuf>,
    frames: u64,
    started: bool,
    start_file: Option<PathBuf>,
    pub window: Vec2,
    title: String,
    pub allow_close: bool,
    style_for: Option<Scheme>,
    pub tray: Option<crate::tray::Tray>,
    pub tray_hide: u8,
    restarts: Restarts,
    /// Reopen at the driver's preferred buffer after a sustained overload instead of the low-latency default.
    safe_buffer: bool,
    high_load_since: Option<Instant>,
    /// Drops waiting for their new plugin files to be examined.
    drops: Vec<file_drop::PendingDrop>,
    /// The patch file a drop on the main window opens once any unsaved changes are dealt with.
    dropped_patch: Option<PathBuf>,
}

fn hwnd_of(cc: &eframe::CreationContext<'_>) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(w)) => w.hwnd.get(),
        _ => 0,
    }
}

pub fn default_file() -> PathBuf {
    settings::dir().join("default.pdl")
}

/// JUCE writes channel sets as binary strings, highest channel first ("11" = channels 1 and 2).
fn chan_bits(v: &[u32]) -> String {
    let n = v.iter().max().map_or(0, |m| m + 1);
    (0..n).rev().map(|i| if v.contains(&i) { '1' } else { '0' }).collect()
}

fn chans_from(s: &str) -> Vec<u32> {
    s.chars().rev().enumerate().filter(|(_, c)| *c == '1').map(|(i, _)| i as u32).collect()
}

fn device_el(a: &AudioConfig) -> El {
    let mut el = El::new("DEVICESETUP")
        .attr("deviceType", &a.backend)
        .attr("audioOutputDeviceName", &a.device)
        .attr("audioInputDeviceName", &a.input_device)
        .attr("audioDeviceRate", a.sample_rate)
        .attr("audioDeviceBufferSize", a.buffer_size)
        .attr("audioDeviceInChans", chan_bits(&a.input_channels))
        .attr("audioDeviceOutChans", chan_bits(&a.output_channels));
    if !a.input_backend.is_empty() {
        el = el.attr("inputDeviceType", &a.input_backend);
    }
    el
}

fn device_from(e: &El) -> AudioConfig {
    let s = |k: &str, d: &str| e.get(k).unwrap_or(d).to_string();
    AudioConfig {
        backend: s("deviceType", "Windows Audio"),
        input_backend: s("inputDeviceType", ""),
        device: s("audioOutputDeviceName", ""),
        input_device: s("audioInputDeviceName", ""),
        sample_rate: e.get_f("audioDeviceRate", 0.0),
        buffer_size: e.get_i("audioDeviceBufferSize", 0).max(0) as u32,
        input_channels: chans_from(&s("audioDeviceInChans", "11")),
        output_channels: chans_from(&s("audioDeviceOutChans", "11")),
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, shot: Option<PathBuf>, start_file: Option<PathBuf>) -> App {
        // The check picture always shows a fresh, plugin-free setup.
        let settings = if shot.is_some() { Settings::default() } else { Settings::load() };
        crate::settings::publish_recent(&settings.recent_sounds);
        let scheme = crate::dialogs::load_scheme(&settings.colour_scheme).unwrap_or_default();
        let (tx, rx) = mpsc::channel();
        let mut app = App {
            mappings: Mappings::default(),
            osc_addresses: Default::default(),
            settings,
            scheme,
            engine: Engine::new(),
            graph: Graph::default(),
            latency_routes: LatencyRoutes::default(),
            next_latency_refresh: Instant::now(),
            latency_text: String::new(),
            latency: LatencyReading::default(),
            field: Field::default(),
            patches: vec![Patch::untitled(120.0)],
            current: 0,
            file: None,
            dirty: false,
            tap: TapTempo::default(),
            tempo_text: "120.00".into(),
            menu: MenuState::default(),
            combo_open: false,
            patch_combo: Rect::NOTHING,
            pc_notice: None,
            pending: Vec::new(),
            dlg: Dialogs::default(),
            preset_bars: Default::default(),
            log: VecDeque::new(),
            tx,
            rx,
            midi: midi::Inputs::default(),
            osc: None,
            hwnd: hwnd_of(cc),
            egui_ctx: cc.egui_ctx.clone(),
            shot,
            frames: 0,
            started: false,
            start_file,
            window: vec2(1010.0, 573.0),
            title: String::new(),
            allow_close: false,
            style_for: None,
            tray: None,
            tray_hide: 0,
            restarts: Restarts::default(),
            safe_buffer: false,
            high_load_since: None,
            drops: Vec::new(),
            dropped_patch: None,
        };
        app.start_presets();
        crate::subwin::set_main(app.hwnd);
        if app.shot.is_some() {
            // The check picture is of the main window, so its dialogs are drawn inside it.
            cc.egui_ctx.set_embed_viewports(true);
        }
        if app.shot.is_none() {
            match Mappings::load(&settings::dir(), &app.settings.app_mappings) {
                Ok(mappings) => {
                    app.mappings = mappings;
                    app.settings.app_mappings.clear();
                }
                Err(e) => app.message("Application Mappings", &e.to_string()),
            }
            app_mappings::keyboard::install(app.hwnd, app.tx.clone(), &app.egui_ctx, &app.mappings);
            if let Err(e) = app.open_device() {
                app.message("Audio Device Error", &e);
            }
            app.open_midi();
            app.open_osc();
            watchdog::watch(app.hwnd);
        }
        app
    }

    pub fn message(&mut self, title: &str, text: &str) {
        self.dlg.messages.push((title.to_string(), text.to_string(), None));
    }

    /// A message raised by a dialog of its own: centred on and owned by that window.
    pub fn message_in(&mut self, owner: ViewportId, title: &str, text: &str) {
        self.dlg.messages.push((title.to_string(), text.to_string(), Some(owner)));
    }

    pub fn log(&mut self, s: String) {
        if self.log.len() >= LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(s);
    }

    pub fn ctx(&self) -> Ctx {
        Ctx {
            sample_rate: self.engine.sample_rate(),
            block: self.engine.block(),
            dev_ins: self.engine.active_ins(),
            dev_outs: self.engine.active_outs(),
            window: self.window,
            audio_in: self.settings.audio_input,
            midi_in: self.settings.midi_input,
            osc_in: self.settings.osc_input,
        }
    }

    /// Hands the audio thread a fresh, pre-built processing plan for the current patch.
    pub fn rebuild(&mut self) {
        let plan = Plan::build(&self.graph.desc(), self.engine.block(), self.engine.active_ins(), self.engine.active_outs());
        self.latency_routes = plan.latency_routes();
        self.next_latency_refresh = Instant::now();
        self.engine.set_plan(plan);
    }

    fn refresh_latency(&mut self) {
        let now = Instant::now();
        if now >= self.next_latency_refresh {
            let nodes: std::collections::HashMap<_, _> = self.graph.nodes.iter().map(|n| (n.id, n)).collect();
            let samples = self.latency_routes.output_samples(|id| nodes.get(&id).map_or(NodeLatency::Silent, |n| n.latency()));
            self.latency = LatencyReading {
                plugin_ms: samples as f64 * 1000.0 / self.engine.sample_rate(),
                devices: self.engine.mixed_delay(),
            };
            self.latency_text = format!("Latency: {:.2} ms", self.latency.total_ms());
            self.next_latency_refresh = now + LATENCY_REFRESH;
            self.check_overload(now);
        }
        if !self.engine.running {
            self.egui_ctx.request_repaint_after(self.next_latency_refresh - now);
        }
    }

    /// If the low-latency default buffer keeps the callback above 75% busy, reopen once at
    /// the device's preferred buffer size rather than let dropouts continue.
    fn check_overload(&mut self, now: Instant) {
        if !self.engine.running || self.safe_buffer {
            self.high_load_since = None;
            return;
        }
        let low = self.engine.info.as_ref().is_some_and(|i| i.low_latency_buffer && i.preferred_block > 0);
        if low && self.engine.cpu() > 0.75 {
            let since = *self.high_load_since.get_or_insert(now);
            if now.duration_since(since) >= Duration::from_secs(2) {
                self.safe_buffer = true;
                self.high_load_since = None;
                self.log("The audio callback is overloaded with the reduced buffer; reopening at the device's preferred buffer size.".into());
                if let Err(e) = self.start_device() {
                    self.message("Audio Device Error", &e);
                }
            }
        } else {
            self.high_load_since = None;
        }
    }

    /// (Re)opens the configured audio device and starts it.
    pub fn open_device(&mut self) -> Result<(), String> {
        // Opened by hand (or by a patch file): automatic restarts may start over.
        self.restarts = Restarts::default();
        self.safe_buffer = false;
        self.high_load_since = None;
        self.start_device()
    }

    fn start_device(&mut self) -> Result<(), String> {
        let _stage = watchdog::enter(Stage::AudioDevice);
        let mut cfg = self.settings.audio.clone();
        if self.safe_buffer && cfg.buffer_size == 0 {
            if let Some(preferred) = self.engine.info.as_ref().map(|i| i.preferred_block).filter(|&b| b > 0) {
                cfg.buffer_size = preferred;
            }
        }
        let r = self.engine.open(&cfg, self.hwnd);
        self.graph.set_device_channels(self.engine.active_ins(), self.engine.active_outs());
        // Nothing is running now, so every processor can be prepared for the new rate and size.
        unsafe { self.graph.prepare_all(self.engine.sample_rate(), self.engine.block()) };
        self.rebuild();
        r?;
        self.engine.start()
    }

    /// Restarts the device when its driver asks for it (see Restarts).
    fn check_device(&mut self, ctx: &Context) {
        let asked = self.engine.running && self.engine.device_lost();
        match self.restarts.poll(Instant::now(), asked) {
            Restart::No => {}
            Restart::After(wait) => ctx.request_repaint_after(wait),
            Restart::Now => {
                self.log("The audio driver asked for a restart; restarting the audio device.".into());
                if let Err(e) = self.start_device() {
                    self.message("Audio Device Error", &e);
                }
            }
            Restart::HeldBack { first } => {
                if first {
                    self.log("The audio driver keeps asking to be restarted; restarts are spaced out.".into());
                    self.message(
                        "Audio Device Error",
                        "The audio driver keeps asking to be restarted, so restarts are now spaced out to keep the program responsive. If the sound stops, press Apply in the Audio Settings.",
                    );
                }
            }
        }
    }

    pub fn open_midi(&mut self) {
        self.midi = midi::Inputs::default();
        let (inputs, errors) = midi::Inputs::open(&self.settings.midi_inputs, self.engine.midi_tx.clone(), self.tx.clone(), self.egui_ctx.clone());
        self.midi = inputs;
        for e in errors {
            self.log(e);
        }
    }

    /// (Re)starts OSC listening with the current port and multicast address. Like the original
    /// (0x14003b190), it only listens while the OSC Input box is shown.
    pub fn open_osc(&mut self) {
        self.osc = None;
        if !self.settings.osc_input {
            return;
        }
        let port = self.settings.osc_port;
        let group = self.settings.osc_multicast.trim().to_string();
        let multicast = match group.parse() {
            Ok(a) => Some(a),
            Err(_) if group.is_empty() => None,
            Err(_) => {
                self.log(format!("OSC: \"{group}\" is not an IPv4 address; listening without multicast"));
                None
            }
        };
        match osc::Server::start(port, multicast, self.engine.osc_tx.clone(), self.tx.clone(), self.egui_ctx.clone()) {
            Ok(s) => {
                if let Some(w) = &s.warning {
                    self.log(format!("OSC: {w}"));
                }
                self.osc = Some(s);
            }
            Err(e) => self.log(format!("OSC: could not listen on port {port}: {e}")),
        }
    }

    // ---- patches ----

    pub fn store_current(&mut self) {
        let Some(p) = self.patches.get(self.current) else { return };
        let (name, tempo) = (p.name.clone(), p.tempo);
        let el = self.graph.to_patch_el(&name, tempo);
        self.patches[self.current].el = Some(el);
    }

    /// Remembers which editors are open, and where a plugin's window sits, so the next save
    /// writes windowOpen / uiLastX / uiLastY the way the original does (0x14002d9e0).
    fn remember_editors(&mut self) {
        let builtins = self.dlg.editors.clone();
        for n in &mut self.graph.nodes {
            if n.is_io() {
                continue;
            }
            let open = match &n.kind {
                NodeKind::Plugin(p) => p.editor_open(),
                NodeKind::Builtin(_) => builtins.contains(&n.id),
                _ => false,
            };
            let (x, y) = match &n.kind {
                NodeKind::Plugin(p) => p.editor_window().map(|w| w.origin()).unwrap_or((n.ui_x, n.ui_y)),
                _ => (n.ui_x, n.ui_y),
            };
            if n.window_open != open || (open && (n.ui_x, n.ui_y) != (x, y)) {
                n.window_open = open;
                n.ui_x = x;
                n.ui_y = y;
                self.dirty = true;
            }
        }
    }

    pub fn load_current(&mut self) {
        if self.patches.is_empty() {
            self.patches.push(Patch::untitled(120.0));
        }
        self.current = self.current.min(self.patches.len() - 1);
        let ctx = self.ctx();
        let p = &self.patches[self.current];
        let tempo = p.tempo;
        let stored = p.el.is_some();
        let (g, errs) = match &p.el {
            Some(el) => Graph::from_patch_el(el, &ctx),
            None => (Graph::new_default(&ctx), Vec::new()),
        };
        let mut old = std::mem::replace(&mut self.graph, g);
        for n in &mut old.nodes {
            if let Some(pl) = n.plugin() {
                pl.close_editor();
            }
        }
        self.field.selected.clear();
        self.field.stop_rename();
        self.field.close_popups();
        self.field.request_fit();
        self.egui_ctx.request_repaint();
        // switchPatch (0x140039720) clears the field's hint after loading a stored patch.
        if stored {
            self.field.hide_hint();
        }
        self.dlg.mappings = None;
        self.dlg.editors.clear();
        let reopen: Vec<(u32, i32, i32)> = self.graph.nodes.iter().filter(|n| n.window_open && !n.is_io()).map(|n| (n.id, n.ui_x, n.ui_y)).collect();
        // The boxes are new, and with them their bars and what those kept.
        self.preset_bars.clear();
        self.dlg.raise = None;
        self.rebuild();
        for (id, x, y) in reopen {
            self.open_editor(id);
            if let Some(n) = self.graph.node_mut(id) {
                if let Some(p) = n.plugin() {
                    if let Some(w) = p.editor_window() {
                        if x != 0 || y != 0 {
                            w.place(x, y);
                        }
                    }
                }
            }
        }
        // The old processors stay alive inside the old plan until the audio thread lets go of it.
        drop(old);
        self.apply_tempo(tempo);
        if !errs.is_empty() {
            self.message("Patch loading", &errs.join("\n"));
        }
    }

    pub fn select_patch(&mut self, i: usize) {
        if i >= self.patches.len() || i == self.current {
            return;
        }
        self.store_current();
        self.current = i;
        self.load_current();
    }

    pub fn apply_tempo(&mut self, bpm: f64) {
        self.engine.shared.set_tempo(bpm);
        self.tempo_text = format!("{bpm:.2}");
    }

    pub fn set_tempo(&mut self, bpm: f64) {
        let bpm = bpm.clamp(1.0, 999.0);
        if let Some(p) = self.patches.get_mut(self.current) {
            if p.tempo != bpm {
                p.tempo = bpm;
                self.dirty = true;
            }
        }
        self.apply_tempo(bpm);
    }

    // ---- files ----

    pub fn document(&mut self) -> El {
        self.store_current();
        let mut root = El::new("Pedalboard2PatchFile");
        root.children.extend(self.patches.iter().map(Patch::to_el));
        if self.settings.pdl_audio_settings {
            root.children.push(device_el(&self.settings.audio));
        }
        root
    }

    pub fn load_document(&mut self, path: &Path) -> Result<(), String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("Could not locate file: {} ({e})", path.display()))?;
        let root = El::parse(&text)?;
        let mut patches: Vec<Patch> = root
            .named("Patch")
            .map(|p| Patch {
                name: p.get("name").or_else(|| p.get("Name")).unwrap_or(UNTITLED).to_string(),
                tempo: p.get_f("tempo", 120.0),
                el: Some(p.clone()),
            })
            .collect();
        if patches.is_empty() {
            if root.name != "Patch" && root.child("FILTERGRAPH").is_none() {
                return Err(format!("{} doesn't contain any patches.", path.display()));
            }
            patches.push(Patch { name: UNTITLED.into(), tempo: root.get_f("tempo", 120.0), el: Some(root.clone()) });
        }
        if self.settings.pdl_audio_settings {
            if let Some(cfg) = root.child("DEVICESETUP").map(device_from) {
                if cfg != self.settings.audio {
                    let old = std::mem::replace(&mut self.settings.audio, cfg);
                    if self.open_device().is_err() {
                        self.message("Audio Device Error", "Could not initialise audio settings loaded from .pdl file");
                        self.settings.audio = old;
                        let _ = self.open_device();
                    }
                }
            }
        }
        self.current = root.get("currentPatch").and_then(|s| s.parse::<usize>().ok()).filter(|&i| i < patches.len()).unwrap_or(0);
        self.patches = patches;
        self.load_current();
        Ok(())
    }

    pub fn new_file(&mut self) {
        self.file = None;
        let def = default_file();
        let loaded = self.shot.is_none() && def.exists() && self.load_document(&def).is_ok();
        if !loaded {
            self.patches = vec![Patch::untitled(120.0)];
            self.current = 0;
            self.load_current();
        }
        self.dirty = false;
    }

    pub fn open_path(&mut self, p: PathBuf) {
        match self.load_document(&p) {
            Ok(()) => {
                self.settings.last_file = p.display().to_string();
                self.settings.save();
                self.file = Some(p);
                self.dirty = false;
            }
            Err(e) => self.message("File error", &e),
        }
    }

    pub fn pdl_dialog(&self) -> rfd::FileDialog {
        let mut d = rfd::FileDialog::new().add_filter("Patch files", &["pdl"]);
        if let Some(dir) = Path::new(&self.settings.last_file).parent().filter(|d| d.is_dir()) {
            d = d.set_directory(dir);
        }
        d
    }

    pub fn save(&mut self, as_new: bool) -> bool {
        let path = match (&self.file, as_new) {
            (Some(f), false) => Some(f.clone()),
            _ => crate::subwin::save_file(self.pdl_dialog().set_file_name("Untitled.pdl")),
        };
        let Some(mut path) = path else { return false };
        if path.extension().is_none() {
            path.set_extension("pdl");
        }
        let doc = self.document().to_document();
        match std::fs::write(&path, doc) {
            Ok(()) => {
                self.settings.last_file = path.display().to_string();
                self.settings.save();
                self.file = Some(path);
                self.dirty = false;
                true
            }
            Err(e) => {
                self.message("File error", &format!("Could not save {}: {e}", path.display()));
                false
            }
        }
    }

    // ---- commands ----

    /// Runs a command, first asking about unsaved changes where one would be lost.
    pub fn run(&mut self, cmd: Cmd) {
        // File > Exit runs the main window's close-button code in the original (0x140038342
        // calls closeButtonPressed, 0x14001a970): with the tray icon on it only hides the window.
        if matches!(cmd, Cmd::Exit) && self.shot.is_none() && self.hide_to_tray() {
            return;
        }
        if matches!(cmd, Cmd::New | Cmd::Open | Cmd::OpenDropped | Cmd::Exit | Cmd::Quit) && self.dirty && self.shot.is_none() {
            self.dlg.confirm = Some(cmd);
            return;
        }
        self.run_now(cmd);
    }

    pub fn run_now(&mut self, cmd: Cmd) {
        let sh = self.engine.shared.clone();
        // A window that's already open comes to the front.
        let window = match cmd {
            Cmd::MiscSettings => "misc",
            Cmd::AudioSettings => "audio",
            Cmd::PluginList => "plugins",
            Cmd::ColourSchemes => "colours",
            Cmd::AppMappings => "app_maps",
            Cmd::Documentation => "docs",
            Cmd::EventLog => "log",
            Cmd::About => "about",
            _ => "",
        };
        if !window.is_empty() {
            crate::subwin::focus(&self.egui_ctx, crate::subwin::id(window));
        }
        match cmd {
            Cmd::New => self.new_file(),
            Cmd::OpenDropped => {
                if let Some(p) = self.dropped_patch.take() {
                    self.open_path(p);
                }
            }
            Cmd::Open => {
                if let Some(p) = crate::subwin::pick_file(self.pdl_dialog()) {
                    self.open_path(p);
                }
            }
            Cmd::Save => {
                self.save(false);
            }
            Cmd::SaveAs => {
                self.save(true);
            }
            Cmd::SaveAsDefault => {
                let doc = self.document().attr("currentPatch", self.current).to_document();
                let path = default_file();
                let temp = path.with_extension(format!("{}.tmp", std::process::id()));
                let result = std::fs::create_dir_all(settings::dir())
                    .and_then(|_| std::fs::write(&temp, doc))
                    .and_then(|_| std::fs::rename(&temp, &path));
                if let Err(e) = result {
                    let _ = std::fs::remove_file(temp);
                    self.message("File error", &format!("Could not save the default patch file: {e}"));
                }
            }
            Cmd::ResetDefault => {
                let _ = std::fs::remove_file(default_file());
            }
            Cmd::Exit | Cmd::Quit => {
                self.allow_close = true;
                self.egui_ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            Cmd::DeleteConnections => self.delete_selected(),
            Cmd::OrganisePatches => {
                if self.dlg.organiser {
                    crate::subwin::focus(&self.egui_ctx, self.organiser_vid());
                } else {
                    self.dlg.organiser_state = Default::default();
                    self.dlg.organiser_opens += 1;
                }
                self.dlg.organiser = true;
            }
            Cmd::UserPresets => self.open_presets(),
            Cmd::MiscSettings => self.dlg.misc = true,
            Cmd::AudioSettings => self.dlg.open_audio(&self.settings, &self.engine),
            Cmd::PluginList => self.dlg.plugins = Some(Default::default()),
            Cmd::ColourSchemes => self.dlg.open_colours(&self.scheme),
            Cmd::AppMappings => self.dlg.app_maps = true,
            Cmd::Documentation => self.open_documentation(),
            Cmd::EventLog => self.dlg.log = true,
            Cmd::About => self.dlg.about = true,
            Cmd::PrevPatch | Cmd::NextPatch => {
                let n = self.patches.len();
                let i = match (cmd == Cmd::NextPatch, self.current) {
                    (true, c) if c + 1 < n => Some(c + 1),
                    (true, _) if self.settings.loop_patches => Some(0),
                    (false, c) if c > 0 => Some(c - 1),
                    (false, _) if self.settings.loop_patches => Some(n - 1),
                    _ => None,
                };
                if let Some(i) = i {
                    self.select_patch(i);
                }
            }
            Cmd::SelectPatch(i) => self.select_patch(i),
            Cmd::NewPatch => {
                self.store_current();
                self.patches.push(Patch::untitled(sh.tempo()));
                self.current = self.patches.len() - 1;
                self.load_current();
                self.dirty = true;
            }
            Cmd::PlayPause => {
                sh.playing.fetch_xor(true, Ordering::Relaxed);
            }
            Cmd::Rtz => sh.rtz.store(true, Ordering::Relaxed),
            Cmd::TapTempo | Cmd::TimedTap(_) => {
                let time = if let Cmd::TimedTap(time) = cmd { time } else { Instant::now() };
                if let Some(bpm) = self.tap.tap(time) {
                    self.set_tempo(bpm);
                }
            }
        }
    }

    pub fn delete_selected(&mut self) {
        let sel = std::mem::take(&mut self.field.selected);
        if sel.is_empty() {
            return;
        }
        self.graph.conns.retain(|c| !sel.contains(c));
        self.rebuild();
        self.dirty = true;
    }

    pub fn open_editor(&mut self, id: u32) {
        let (owner, top, fixed) = (self.hwnd, self.settings.windows_on_top, self.settings.fixed_size_windows);
        let Some(n) = self.graph.node_mut(id) else { return };
        // A window that wasn't open gets its presets bar filled afresh.
        let mut fresh = false;
        // A plugin's own editor opens in a window of its own; built-ins and plugins without one
        // get theirs in a window inside this one (the generic editor for plugins).
        let r = match &mut n.kind {
            NodeKind::Plugin(p) if p.has_editor() => {
                let _stage = watchdog::enter(Stage::PluginEditor);
                fresh = !p.editor_open();
                p.open_editor(owner, top, fixed)
            }
            NodeKind::Builtin(_) | NodeKind::Plugin(_) => {
                if !self.dlg.editors.contains(&id) {
                    self.dlg.editors.push(id);
                    fresh = true;
                }
                self.dlg.raise = Some(id);
                Ok(())
            }
            _ => Ok(()),
        };
        match r {
            Ok(()) if fresh => self.open_bar(id),
            Ok(()) => {}
            Err(e) => self.message("Plugin editor", &e),
        }
    }

    fn apply(&mut self, acts: Vec<Action>) {
        let mut changed = false;
        for a in acts {
            match a {
                Action::AddBuiltin(k, pos) => {
                    let ctx = self.ctx();
                    self.graph.add_builtin(k, pos, &ctx);
                    self.field.hide_hint();
                    changed = true;
                }
                Action::AddPlugin(i, pos) => {
                    let Some(info) = self.settings.plugins.get(i).cloned() else { continue };
                    let ctx = self.ctx();
                    match self.graph.add_plugin(&info, pos, &ctx) {
                        Ok(_) => {
                            self.field.hide_hint();
                            changed = true;
                        }
                        // addFilter (0x14002c6b0) titles its failure message this way.
                        Err(e) => self.message("Couldn't create filter", &format!("Could not load {}:\n{e}", info.name)),
                    }
                }
                Action::Connected(_, dst, param) => {
                    changed = true;
                    if param && self.settings.auto_mappings_window {
                        self.dlg.mappings = Some(dst);
                    }
                }
                Action::Moved | Action::Renamed => self.dirty = true,
                Action::OpenEditor(id) => self.open_editor(id),
                Action::OpenMappings(id) => self.dlg.mappings = Some(id),
                Action::Bypass(id) => {
                    if let Some(n) = self.graph.node(id) {
                        n.set_bypass(!n.bypassed());
                        self.next_latency_refresh = Instant::now();
                        self.dirty = true;
                    }
                }
                Action::Delete(id) => {
                    if let Some(mut n) = self.graph.remove(id) {
                        if let Some(p) = n.plugin() {
                            p.close_editor();
                        }
                        self.rebuild();
                        self.dirty = true;
                        self.dlg.editors.retain(|e| *e != id);
                        self.preset_bars.remove(&id);
                        if self.dlg.mappings == Some(id) {
                            self.dlg.mappings = None;
                        }
                    }
                }
                Action::SetProgram(id, k) => {
                    if let Some(n) = self.graph.node_mut(id) {
                        if let Some(p) = n.plugin() {
                            p.set_program(k);
                            n.user_preset = None;
                            self.dirty = true;
                        }
                    }
                    self.sync_bar(id);
                }
                Action::UserPresets(_) => self.open_presets(),
                Action::FilesDropped(files, at) => self.files_dropped(files, at),
            }
        }
        if changed {
            self.rebuild();
            self.dirty = true;
        }
    }

    // ---- MIDI and OSC arriving at the window ----

    fn on_midi(&mut self, b: &[u8], received: Instant) {
        let Some(&s) = b.first() else { return };
        let ch = (s & 0x0F) + 1;
        match (s & 0xF0, b.len()) {
            (0xB0, 3..) => {
                self.log(format!("MIDI CC message received: CC={} val={} chan={ch}", b[1], b[2]));
                if self.dlg.app_draft.prompting() {
                    self.dlg.app_draft.learn_cc(b[1]);
                } else {
                    self.learn_cc(b[1]);
                    self.mappings.midi(b[1], ch, b[2], received, &mut self.pending);
                }
            }
            (0x90, 3..) if b[2] > 0 => self.log(format!("MIDI Note On message received: note={} vel={} chan={ch}", b[1], b[2])),
            (0x80 | 0x90, 3..) => self.log(format!("MIDI Note Off message received: note={} chan={ch}", b[1])),
            (0xC0, 2..) => {
                self.log(format!("MIDI Program Change message received: prog={} chan={ch}", b[1]));
                if self.settings.midi_program_change {
                    if (b[1] as usize) < self.patches.len() {
                        self.pc_notice = None;
                        self.pending.push(Cmd::SelectPatch(b[1] as usize));
                    } else {
                        self.pc_notice = Some((b[1], self.egui_ctx.input(|i| i.time)));
                    }
                }
            }
            (0xF0, 6..) if s == 0xF0 && b[1] == 0x7F && b[3] == 0x06 => {
                self.log(format!("MIDI Machine Control message received: command={}", b[4]));
                if self.settings.mmc_transport {
                    let sh = &self.engine.shared;
                    match b[4] {
                        0x01 | 0x09 => sh.playing.store(false, Ordering::Relaxed),
                        0x02 | 0x03 => sh.playing.store(true, Ordering::Relaxed),
                        0x05 => sh.rtz.store(true, Ordering::Relaxed),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn on_osc(&mut self, address: String, tags: String, args: Vec<osc::Arg>, received: Instant) {
        let list = |f: &dyn Fn(&osc::Arg) -> Option<String>| args.iter().filter_map(f).collect::<Vec<_>>().join(",");
        let floats = list(&|a| if let osc::Arg::F(v) = a { Some(v.to_string()) } else { None });
        let ints = list(&|a| if let osc::Arg::I(v) = a { Some(v.to_string()) } else { None });
        let strs = list(&|a| if let osc::Arg::S(v) = a { Some(v.clone()) } else { None });
        self.log(format!("OSC Message received. address={address} typetag={tags} float value(s)={floats} int value(s)={ints} string value(s)={strs}"));
        if !self.dlg.app_draft.prompting() {
            self.mappings.osc(&address, &args, received, &mut self.pending);
        }
        self.osc_addresses.insert(address);
    }

    fn startup(&mut self) {
        self.started = true;
        self.new_file();
        if let Some(f) = self.start_file.take() {
            if self.shot.is_none() {
                self.open_path(f);
            } else if self.load_document(&f).is_ok() {
                // A picture of a given patch: show it without remembering it as the last file.
                self.file = Some(f);
            }
        }
        self.update_tray();
        if self.tray.is_some() && self.settings.start_in_tray {
            self.tray_hide = 3;
        }
    }

    fn update_title(&mut self, ctx: &Context) {
        let t = match self.file.as_ref().and_then(|f| f.file_stem()) {
            Some(n) => format!("{TITLE} - {}", n.to_string_lossy()),
            None => TITLE.to_string(),
        };
        if t != self.title {
            ctx.send_viewport_cmd(ViewportCommand::Title(t.clone()));
            self.title = t;
        }
    }

    /// `--screenshot`: draw about 120 frames, save the window's picture, then quit.
    fn screenshot(&mut self, ctx: &Context) {
        ctx.request_repaint();
        self.frames += 1;
        let img = ctx.input(|i| i.raw.events.iter().find_map(|e| if let Event::Screenshot { image, .. } = e { Some(image.clone()) } else { None }));
        if let (Some(img), Some(path)) = (img, self.shot.clone()) {
            if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                let _ = std::fs::create_dir_all(dir);
            }
            let bytes: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
            if let Err(e) = image::save_buffer(&path, &bytes, img.size[0] as u32, img.size[1] as u32, image::ExtendedColorType::Rgba8) {
                eprintln!("Could not save {}: {e}", path.display());
            }
            self.allow_close = true;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        } else if self.frames >= 120 && (self.frames - 120) % 60 == 0 {
            ctx.send_viewport_cmd(ViewportCommand::Screenshot(UserData::default()));
        }
        if self.frames > 3000 {
            eprintln!("No screenshot arrived.");
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        watchdog::set_stage(Stage::Frame);
        crate::tray::frame_started();
        self.window = ctx.screen_rect().size();
        if !self.started {
            self.startup();
        }
        if self.style_for.as_ref() != Some(&self.scheme) {
            crate::dialogs::apply_style(ctx, &self.scheme);
            crate::plugins::editor::set_bar_look(crate::presets::look(&self.scheme));
            self.style_for = Some(self.scheme.clone());
        }
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Incoming::Midi(b, received) => self.on_midi(&b, received),
                Incoming::Osc { address, tags, args, received } => self.on_osc(address, tags, args, received),
                Incoming::Shortcut(cmd) => self.pending.push(cmd),
                Incoming::CapturedKey(key) => self.dlg.app_draft.capture_key(key),
            }
        }
        self.engine.collect_garbage();
        self.check_device(ctx);
        // Before the plugins' idle, which may close a window whose bar still has typing to pass on.
        self.bar_events();
        self.poll_drops();
        let sr = self.engine.sample_rate();
        let mut errors = Vec::new();
        {
            let _stage = watchdog::enter(Stage::PluginIdle);
            for n in &mut self.graph.nodes {
                match &mut n.kind {
                    NodeKind::Builtin(b) => {
                        b.tick(sr);
                        errors.extend(b.error.take());
                    }
                    NodeKind::Plugin(p) => {
                        if p.idle() {
                            self.next_latency_refresh = Instant::now();
                        }
                    }
                    _ => {}
                }
            }
        }
        for (title, text) in errors {
            self.message(&title, &text);
        }
        // The main window going to the back lets go of the keyboard, as the other windows do.
        crate::subwin::root_focus(ctx);
        // A prompt keeps the keys and clicks from the main window while it's open.
        crate::subwin::set_modal(self.dlg.import.is_some() || self.dlg.presets.as_ref().is_some_and(|m| m.prompting()) || self.dlg.app_draft.prompting());
        self.tray_frame(ctx);

        let bg = self.scheme.get(colours::WINDOW_BG);
        CentralPanel::default().frame(Frame::NONE.fill(bg)).show(ctx, |ui| {
            let full = ui.max_rect();
            let menu_r = Rect::from_min_size(full.min, vec2(full.width(), MENU_H));
            let panel = Rect::from_min_max(pos2(full.left(), menu_r.bottom()), full.max);
            // The view is (0, 0, W, H-40) in the original's layout code, but its drawn edges
            // (scrollbar rims, corner) sit one pixel lower in the original's picture.
            let field_r = Rect::from_min_max(panel.min, pos2(panel.right(), panel.bottom() - BAR_H + 1.0));
            let acts = self.field.show(ui, field_r, &mut self.graph, &self.scheme, &self.settings.plugins, self.settings.ignore_pin_names);
            let board_took_drop = acts.iter().any(|a| matches!(a, Action::FilesDropped(..)));
            self.apply(acts);
            self.refresh_latency();
            self.bottom_bar(ui, panel);
            self.menu_bar(ui, menu_r);
            if !board_took_drop {
                self.panel_drop(ui, panel);
            }
        });
        self.windows(ctx);
        app_mappings::keyboard::enable(!crate::subwin::typing(ctx) && !crate::subwin::modal()
            && !self.dlg.app_draft.prompting() && self.dlg.confirm.is_none()
            && self.menu.open.is_none() && !self.combo_open && !ctx.memory(|m| m.any_popup_open() || m.top_modal_layer().is_some()));
        self.program_notice(ctx);
        for c in std::mem::take(&mut self.pending) {
            self.run(c);
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close && self.shot.is_none() {
            // The close button hides the window while the tray icon is on (closeButtonPressed,
            // 0x14001a970); the icon's own Quit goes on to close it.
            if !crate::tray::take_quit() && self.hide_to_tray() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            } else if self.dirty {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.dlg.confirm = Some(Cmd::Exit);
            }
        }
        self.update_title(ctx);
        if !self.drops.is_empty() {
            ctx.set_cursor_icon(CursorIcon::Progress);
        }
        if let Some(files) = crate::settings::take_recent() {
            if self.settings.recent_sounds != files {
                self.settings.recent_sounds = files;
                if self.shot.is_none() {
                    self.settings.save();
                }
            }
        }
        self.remember_editors();
        if self.shot.is_some() {
            self.screenshot(ctx);
        } else if self.engine.running {
            // Meters and the CPU display move while audio runs.
            ctx.request_repaint_after(LIVE_FRAME);
        }
        watchdog::set_stage(Stage::Idle);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.engine.stop();
        self.tray = None;
        self.midi = midi::Inputs::default();
        self.osc = None;
        if self.shot.is_none() {
            self.settings.save();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_devices_survive_settings_and_patch_round_trips() {
        let mut cfg: AudioConfig = serde_json::from_str(r#"{"backend":"ASIO","device":"Interface"}"#).unwrap();
        assert!(cfg.input_asio() && cfg.output_asio());
        let legacy = device_from(&device_el(&cfg));
        assert_eq!(legacy, cfg);
        cfg.set_systems(true, false);
        assert_eq!(cfg.input_device, "Interface");
        cfg.device = "Speakers".into();
        cfg.input_channels = vec![1, 3];
        assert_eq!(device_from(&device_el(&cfg)), cfg);
        assert_eq!(serde_json::from_str::<AudioConfig>(&serde_json::to_string(&cfg).unwrap()).unwrap(), cfg);
        cfg.set_systems(true, true);
        assert_eq!(cfg.device, "Interface");
        cfg.set_systems(false, true);
        cfg.input_device = "Microphone".into();
        assert_eq!(device_from(&device_el(&cfg)), cfg);
        let legacy = device_from(&El::new("DEVICESETUP").attr("deviceType", "Windows Audio"));
        assert!(!legacy.input_asio() && !legacy.output_asio());
    }

    #[test]
    fn a_restart_follows_half_a_second_after_the_last_request() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut r = Restarts::default();
        assert_eq!(r.poll(t0, false), Restart::No);
        assert_eq!(r.poll(t0, true), Restart::After(RESET_DELAY));
        // Another request starts the wait over.
        assert_eq!(r.poll(ms(300), true), Restart::After(RESET_DELAY));
        assert_eq!(r.poll(ms(799), false), Restart::After(Duration::from_millis(1)));
        assert_eq!(r.poll(ms(800), false), Restart::Now);
        assert_eq!(r.poll(ms(900), false), Restart::No);
    }

    #[test]
    fn a_driver_that_keeps_asking_is_held_back_for_a_while() {
        let t0 = Instant::now();
        let mut r = Restarts::default();
        let mut t = t0;
        let mut ask_and_wait = |r: &mut Restarts| {
            r.poll(t, true);
            t += RESET_DELAY;
            r.poll(t, false)
        };
        for _ in 0..MAX_RESTARTS {
            assert_eq!(ask_and_wait(&mut r), Restart::Now);
        }
        assert_eq!(ask_and_wait(&mut r), Restart::HeldBack { first: true });
        assert_eq!(ask_and_wait(&mut r), Restart::HeldBack { first: false });
        // Once the earlier restarts are RESTART_SPAN old, a request is honoured again.
        let later = t0 + RESTART_SPAN + RESET_DELAY * (MAX_RESTARTS as u32 + 1);
        r.poll(later, true);
        assert_eq!(r.poll(later + RESET_DELAY, false), Restart::Now);
    }
}
