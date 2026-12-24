//! VST3 hosting: module loading, class scanning, and one plugin instance split into a processor
//! (audio thread) and a UI handle (parameters, programs, state, editor window).

mod com;
mod host;
mod processor;
mod ui;

use self::com::*;
use self::host::*;
use super::{c_text, Loaded, PluginInfo};
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::zeroed;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

const AUDIO_CLASS: &str = "Audio Module Class";
/// MIDI controllers looked up through `IMidiMapping`: 128 CCs, channel pressure, pitch bend.
const MIDI_CTRLS: usize = 130;

/// The binary inside a bundle (`X.vst3/Contents/x86_64-win/X.vst3`) or the file itself.
fn binary_path(path: &Path) -> PathBuf {
    if !path.is_dir() {
        return path.to_path_buf();
    }
    let dir = path.join("Contents").join("x86_64-win");
    let inner = dir.join(path.file_name().unwrap_or_default());
    if inner.is_file() {
        return inner;
    }
    std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("vst3")))
        .unwrap_or(inner)
}

#[mutants::skip] // calls the optional InitDll export of a loaded plugin DLL
unsafe fn init_plugin(lib: &libloading::os::windows::Library) -> Result<(), String> {
    if let Ok(init) = lib.get::<unsafe extern "system" fn() -> bool>(b"InitDll\0") {
        if !init() {
            return Err("The plugin failed to initialise.".into());
        }
    }
    Ok(())
}

/// Loads a module once and keeps it for the life of the program (modules are never unloaded,
/// as on the VST2 side), returning a new reference to its factory.
fn factory(path: &Path) -> Result<Com<FactoryVtbl>, String> {
    static LOADED: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    let bin = binary_path(path);
    let mut loaded = LOADED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&p) = loaded.get(&bin) {
        return unsafe { Com::from_borrowed(p as *mut c_void) }.ok_or_else(|| "The plugin has no factory.".to_string());
    }
    if !bin.is_file() {
        return Err(format!("Could not locate file: {}", bin.display()));
    }
    unsafe {
        use libloading::os::windows::{Library, LOAD_WITH_ALTERED_SEARCH_PATH};
        let lib = Library::load_with_flags(&bin, LOAD_WITH_ALTERED_SEARCH_PATH).map_err(|e| format!("Could not load the plugin: {e}"))?;
        init_plugin(&lib)?;
        let get = *lib
            .get::<unsafe extern "system" fn() -> *mut c_void>(b"GetPluginFactory\0")
            .map_err(|_| "This file is not a VST3 plugin.".to_string())?;
        let f: Com<FactoryVtbl> = Com::from_raw(get()).ok_or("The plugin has no factory.")?;
        if let Some(f3) = f.query::<Factory3Vtbl>(&IID_PLUGIN_FACTORY3) {
            (f3.vt().set_host_context)(f3.ptr(), host_context());
        }
        std::mem::forget(lib);
        add_ref(f.ptr()); // the table's own reference
        loaded.insert(bin, f.ptr() as usize);
        Ok(f)
    }
}

#[derive(Default)]
struct ClassEntry {
    cid: Tuid,
    name: String,
    category: String,
    sub: String,
    vendor: String,
    version: String,
}

fn is_audio_class(c: &ClassEntry) -> bool {
    c.category == AUDIO_CLASS
}

/// The class matching `want`, or the only audio class when there is just one.
fn select_class<'a>(audio: &'a [ClassEntry], want: Option<Tuid>) -> Option<&'a ClassEntry> {
    audio.iter().find(|c| Some(c.cid) == want).or(if audio.len() == 1 { audio.first() } else { None })
}

fn check_sample_size(res: TResult) -> Result<(), String> {
    if res != OK { Err("The plugin can't process 32-bit audio.".into()) } else { Ok(()) }
}

unsafe fn classes(f: &Com<FactoryVtbl>) -> Vec<ClassEntry> {
    let mut fi: FactoryInfo = zeroed();
    let vendor = if (f.vt().get_factory_info)(f.ptr(), &mut fi) == OK { c_text(&fi.vendor) } else { String::new() };
    let f2 = f.query::<Factory2Vtbl>(&IID_PLUGIN_FACTORY2);
    let f3 = f.query::<Factory3Vtbl>(&IID_PLUGIN_FACTORY3);
    let mut out = Vec::new();
    for i in 0..(f.vt().count_classes)(f.ptr()).clamp(0, 1000) {
        let mut w: ClassInfoW = zeroed();
        let mut c2: ClassInfo2 = zeroed();
        let mut c1: ClassInfo = zeroed();
        let mut e = if f3.as_ref().is_some_and(|f3| (f3.vt().get_class_info_unicode)(f3.ptr(), i, &mut w) == OK) {
            ClassEntry {
                cid: w.cid,
                name: wstr(&w.name),
                category: c_text(&w.category),
                sub: c_text(&w.sub_categories),
                vendor: wstr(&w.vendor),
                version: wstr(&w.version),
            }
        } else if f2.as_ref().is_some_and(|f2| (f2.vt().get_class_info2)(f2.ptr(), i, &mut c2) == OK) {
            ClassEntry {
                cid: c2.cid,
                name: c_text(&c2.name),
                category: c_text(&c2.category),
                sub: c_text(&c2.sub_categories),
                vendor: c_text(&c2.vendor),
                version: c_text(&c2.version),
            }
        } else if (f.vt().get_class_info)(f.ptr(), i, &mut c1) == OK {
            ClassEntry { cid: c1.cid, name: c_text(&c1.name), category: c_text(&c1.category), ..Default::default() }
        } else {
            continue;
        };
        if e.vendor.is_empty() {
            e.vendor = vendor.clone();
        }
        out.push(e);
    }
    out
}

/// One created plugin. It is torn down when both the processor and the UI handle are gone,
/// which always happens on the UI thread (the engine returns retired processors there).
struct Instance {
    component: Com<ComponentVtbl>,
    processor: Com<AudioProcessorVtbl>,
    controller: Option<Com<EditControllerVtbl>>,
    /// The controller is its own object rather than the component itself.
    separate: bool,
    links: Option<(Com<ConnectionPointVtbl>, Com<ConnectionPointVtbl>)>,
    handler: *mut c_void,
    active: AtomicBool,
    latency_samples: AtomicU32,
}

unsafe impl Send for Instance {}
unsafe impl Sync for Instance {}

impl Instance {
    unsafe fn create(f: &Com<FactoryVtbl>, cid: &Tuid) -> Result<Instance, String> {
        let mut raw = null_mut();
        (f.vt().create_instance)(f.ptr(), cid, &IID_COMPONENT, &mut raw);
        let component: Com<ComponentVtbl> = Com::from_raw(raw).ok_or("The plugin could not be created.")?;
        if (component.vt().initialize)(component.ptr(), host_context()) != OK {
            return Err("The plugin failed to initialise.".into());
        }
        let Some(processor) = component.query::<AudioProcessorVtbl>(&IID_AUDIO_PROCESSOR) else {
            (component.vt().terminate)(component.ptr());
            return Err("The plugin has no audio processor.".into());
        };
        Ok(Instance {
            component, processor, controller: None, separate: false, links: None, handler: null_mut(),
            active: AtomicBool::new(false), latency_samples: AtomicU32::new(0),
        })
    }

    /// Finds or creates the edit controller, connects the two halves and gives the controller
    /// the processor's current state.
    unsafe fn attach_controller(&mut self, f: &Com<FactoryVtbl>) {
        let c = &self.component;
        if let Some(ctrl) = c.query::<EditControllerVtbl>(&IID_EDIT_CONTROLLER) {
            self.controller = Some(ctrl);
        } else {
            let mut ccid: Tuid = [0; 16];
            let mut raw = null_mut();
            if (c.vt().get_controller_class_id)(c.ptr(), &mut ccid) == OK
                && ccid != [0; 16]
                && (f.vt().create_instance)(f.ptr(), &ccid, &IID_EDIT_CONTROLLER, &mut raw) == OK
            {
                if let Some(ctrl) = Com::<EditControllerVtbl>::from_raw(raw) {
                    if (ctrl.vt().initialize)(ctrl.ptr(), host_context()) == OK {
                        self.separate = true;
                        self.controller = Some(ctrl);
                    }
                }
            }
        }
        let Some(ctrl) = &self.controller else { return };
        if self.separate {
            let a = c.query::<ConnectionPointVtbl>(&IID_CONNECTION_POINT);
            let b = ctrl.query::<ConnectionPointVtbl>(&IID_CONNECTION_POINT);
            if let (Some(a), Some(b)) = (a, b) {
                (a.vt().connect)(a.ptr(), b.ptr());
                (b.vt().connect)(b.ptr(), a.ptr());
                self.links = Some((a, b));
            }
        }
        let s = MemStream::new(Vec::new());
        if (c.vt().get_state)(c.ptr(), s.ptr()) == OK {
            s.rewind();
            (ctrl.vt().set_component_state)(ctrl.ptr(), s.ptr());
        }
    }

    /// setupProcessing → setActive(true) → setProcessing(true), stopping first if running.
    unsafe fn activate(&self, sample_rate: f64, block: usize) {
        self.deactivate();
        let mut setup = ProcessSetup { process_mode: MODE_REALTIME, sample_size: SAMPLE_32, max_samples: block as i32, sample_rate };
        (self.processor.vt().setup_processing)(self.processor.ptr(), &mut setup);
        self.start_processing();
    }

    unsafe fn start_processing(&self) {
        (self.component.vt().set_active)(self.component.ptr(), 1);
        let latency = (self.processor.vt().get_latency_samples)(self.processor.ptr());
        self.latency_samples.store(latency, Relaxed);
        (self.processor.vt().set_processing)(self.processor.ptr(), 1);
        self.active.store(true, Relaxed);
    }

    unsafe fn deactivate(&self) {
        if self.active.swap(false, Relaxed) {
            (self.processor.vt().set_processing)(self.processor.ptr(), 0);
            (self.component.vt().set_active)(self.component.ptr(), 0);
        }
    }

    /// Turns on the first audio bus each way and the first event input, turns other audio
    /// buses off, and returns every audio bus's channel count (inputs, outputs).
    unsafe fn setup_buses(&self) -> (Vec<i32>, Vec<i32>) {
        let c = &self.component;
        let mut dirs = [Vec::new(), Vec::new()];
        for (dir, chans) in [DIR_IN, DIR_OUT].into_iter().zip(dirs.iter_mut()) {
            for b in 0..(c.vt().get_bus_count)(c.ptr(), MEDIA_AUDIO, dir).clamp(0, 16) {
                let mut info: BusInfo = zeroed();
                let n = if (c.vt().get_bus_info)(c.ptr(), MEDIA_AUDIO, dir, b, &mut info) == OK { info.channel_count.clamp(0, 64) } else { 0 };
                (c.vt().activate_bus)(c.ptr(), MEDIA_AUDIO, dir, b, (b == 0) as u8);
                chans.push(n);
            }
        }
        if (c.vt().get_bus_count)(c.ptr(), MEDIA_EVENT, DIR_IN) > 0 {
            (c.vt().activate_bus)(c.ptr(), MEDIA_EVENT, DIR_IN, 0, 1);
        }
        let [ins, outs] = dirs;
        (ins, outs)
    }

    /// Labels for the audio buses' channels, taken from the component's bus names. VST3 has no
    /// per-pin names, so a multi-channel bus shows its name followed by the channel number
    /// ("Input 1", "Input 2" for a bus called "Input"). Empty labels fall back to "Input N".
    unsafe fn bus_names(&self, dir: i32) -> Vec<String> {
        let c = &self.component;
        let mut buses = Vec::new();
        for b in 0..(c.vt().get_bus_count)(c.ptr(), MEDIA_AUDIO, dir).clamp(0, 16) {
            let mut info: BusInfo = zeroed();
            if (c.vt().get_bus_info)(c.ptr(), MEDIA_AUDIO, dir, b, &mut info) != OK {
                continue;
            }
            buses.push((wstr(&info.name).trim().to_string(), info.channel_count.clamp(0, 64) as usize));
        }
        bus_channel_names(&buses)
    }
}

/// Expands bus names to one label per channel. A multi-channel bus adds the channel number so
/// a bus called "Input" gives "Input 1", "Input 2"; an unnamed bus leaves empty labels for the
/// default "Input N"/"Output N" fallback.
fn bus_channel_names(buses: &[(String, usize)]) -> Vec<String> {
    let mut out = Vec::new();
    for (name, count) in buses {
        for ch in 0..*count {
            out.push(if name.is_empty() {
                String::new()
            } else if *count > 1 {
                format!("{name} {}", ch + 1)
            } else {
                name.clone()
            });
        }
    }
    out
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            self.deactivate();
            if let Some((a, b)) = self.links.take() {
                (a.vt().disconnect)(a.ptr(), b.ptr());
                (b.vt().disconnect)(b.ptr(), a.ptr());
            }
            if let Some(ctrl) = self.controller.take() {
                (ctrl.vt().set_component_handler)(ctrl.ptr(), null_mut());
                if self.separate {
                    (ctrl.vt().terminate)(ctrl.ptr());
                }
            }
            (self.component.vt().terminate)(self.component.ptr());
            if !self.handler.is_null() {
                release(self.handler);
            }
        }
    }
}

#[derive(Clone)]
struct Param {
    id: u32,
    title: String,
    flags: i32,
    steps: i32,
}

unsafe fn read_params(inst: &Instance) -> Vec<Param> {
    let mut out = Vec::new();
    if let Some(c) = &inst.controller {
        for i in 0..(c.vt().get_parameter_count)(c.ptr()).clamp(0, 65536) {
            let mut p: ParameterInfo = zeroed();
            if (c.vt().get_parameter_info)(c.ptr(), i, &mut p) == OK {
                out.push(Param { id: p.id, title: wstr(&p.title), flags: p.flags, steps: p.step_count });
            }
        }
    }
    out
}

/// Channel × controller → parameter id (`u32::MAX` where the plugin maps nothing).
unsafe fn read_midi_map(inst: &Instance) -> Vec<u32> {
    let mut map = vec![u32::MAX; 16 * MIDI_CTRLS];
    if let Some(mm) = inst.controller.as_ref().and_then(|c| c.query::<MidiMappingVtbl>(&IID_MIDI_MAPPING)) {
        for ch in 0..16 {
            for cc in 0..MIDI_CTRLS {
                let mut id = 0u32;
                if (mm.vt().get_midi_controller_assignment)(mm.ptr(), 0, ch as i16, cc as i16, &mut id) == OK {
                    map[ch * MIDI_CTRLS + cc] = id;
                }
            }
        }
    }
    map
}

/// Lists the effects and instruments in a `.vst3` file or bundle (run in the scan child process).
pub fn scan(path: &Path) -> Result<Vec<PluginInfo>, String> {
    unsafe {
        use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let f = factory(path)?;
        let mut out = Vec::new();
        for c in classes(&f).into_iter().filter(|c| is_audio_class(c)) {
            // Channel counts need a live instance; one that refuses is listed as stereo.
            let (ins, outs) = match Instance::create(&f, &c.cid) {
                Ok(inst) => {
                    let (i, o) = inst.setup_buses();
                    (i.first().copied().unwrap_or(0), o.first().copied().unwrap_or(0))
                }
                Err(_) => (2, 2),
            };
            out.push(PluginInfo {
                is_instrument: c.sub.contains("Instrument"),
                name: c.name,
                format: "VST3".into(),
                category: c.sub,
                manufacturer: c.vendor,
                version: c.version,
                file: path.to_string_lossy().into_owned(),
                uid: hex(&c.cid),
                num_inputs: ins as u32,
                num_outputs: outs as u32,
            });
        }
        if out.is_empty() {
            Err("No effects or instruments were found in this file.".into())
        } else {
            Ok(out)
        }
    }
}

pub fn load(info: &PluginInfo, sample_rate: f64, block: usize) -> Result<Loaded, String> {
    let f = factory(Path::new(&info.file))?;
    unsafe {
        let audio: Vec<ClassEntry> = classes(&f).into_iter().filter(|c| is_audio_class(c)).collect();
        let want = parse_hex(&info.uid);
        let class = select_class(&audio, want)
            .ok_or_else(|| format!("{} was not found in {}.", info.name, super::file_name(&info.file)))?;
        let mut inst = Instance::create(&f, &class.cid)?;
        let sample_size = (inst.processor.vt().can_process_sample_size)(inst.processor.ptr(), SAMPLE_32);
        check_sample_size(sample_size)?;
        inst.attach_controller(&f);
        let (in_ch, out_ch) = inst.setup_buses();
        let in_names = inst.bus_names(DIR_IN);
        let out_names = inst.bus_names(DIR_OUT);
        let (to_audio, from_ui) = rtrb::RingBuffer::new(1024);
        let (to_ui, from_audio) = rtrb::RingBuffer::new(1024);
        let shared = Arc::new(Shared { to_audio: Mutex::new(to_audio), processing: Mutex::new(from_ui), restart: AtomicI32::new(0) });
        inst.handler = new_handler(shared.clone());
        if let Some(c) = &inst.controller {
            (c.vt().set_component_handler)(c.ptr(), inst.handler);
        }
        let params = read_params(&inst);
        let midi_map = read_midi_map(&inst);
        let block = block.max(16);
        inst.activate(sample_rate, block);
        let inst = Arc::new(inst);
        let ins = in_ch.first().copied().unwrap_or(0) as usize;
        let outs = out_ch.first().copied().unwrap_or(0) as usize;
        let name = if info.name.is_empty() { class.name.clone() } else { info.name.clone() };
        let ids = params.iter().map(|p| p.id).collect();
        let proc_ = processor::V3Proc::new(inst.clone(), in_ch, out_ch, ids, midi_map, shared.clone(), to_ui, block);
        let ui = ui::V3Ui::new(inst, name, params, shared, from_audio, in_names, out_names);
        Ok(Loaded { ui: Box::new(ui), proc_: Box::new(proc_), ins, outs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{ProcessArgs, Transport};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE};

    #[test]
    fn vst3_bus_names_expand_to_one_label_per_channel() {
        let names = bus_channel_names(&[("Input".into(), 2), ("Sidechain".into(), 1), ("".into(), 2)]);
        assert_eq!(names, vec!["Input 1", "Input 2", "Sidechain", "", ""]);
        assert!(bus_channel_names(&[]).is_empty());
        assert_eq!(
            bus_channel_names(&[("Out".into(), 3), ("".into(), 1), ("Mono".into(), 0)]),
            vec!["Out 1", "Out 2", "Out 3", ""]
        );
    }

    static NEXT_TMP: AtomicUsize = AtomicUsize::new(0);

    fn tmp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "pedalhost-vst3-test-{}-{}-{tag}",
            std::process::id(),
            NEXT_TMP.fetch_add(1, Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn binary_path_finds_files_and_bundle_binaries() {
        let root = tmp_dir("binary-path");
        let plain = root.join("Plain.vst3");
        std::fs::write(&plain, b"").unwrap();
        assert_eq!(binary_path(&plain), plain);
        let missing = root.join("Missing.vst3");
        assert_eq!(binary_path(&missing), missing);

        let good = root.join("Good.vst3");
        let good_win = good.join("Contents").join("x86_64-win");
        std::fs::create_dir_all(&good_win).unwrap();
        std::fs::write(good_win.join("Good.vst3"), b"").unwrap();
        assert_eq!(binary_path(&good), good_win.join("Good.vst3"));

        let upper = root.join("Upper.vst3");
        let upper_win = upper.join("Contents").join("x86_64-win");
        std::fs::create_dir_all(&upper_win).unwrap();
        std::fs::write(upper_win.join("readme.txt"), b"").unwrap();
        std::fs::write(upper_win.join("Plugin.VST3"), b"").unwrap();
        assert_eq!(binary_path(&upper), upper_win.join("Plugin.VST3"));

        // A directory or a non-VST3 file in the bundle isn't chosen as the binary.
        let wrong = root.join("Wrong.vst3");
        let wrong_win = wrong.join("Contents").join("x86_64-win");
        std::fs::create_dir_all(wrong_win.join("Fake.vst3")).unwrap();
        std::fs::write(wrong_win.join("readme.txt"), b"").unwrap();
        assert_eq!(binary_path(&wrong), wrong_win.join("Wrong.vst3"));

        let empty = root.join("Empty.vst3");
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(binary_path(&empty), empty.join("Contents").join("x86_64-win").join("Empty.vst3"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn factory_scan_and_load_report_missing_or_invalid_plugin_files() {
        let root = tmp_dir("errors");
        let missing = root.join("Missing.vst3");
        let err = match factory(&missing) {
            Err(e) => e,
            Ok(_) => panic!("factory accepted a missing file"),
        };
        assert!(err.contains("Could not locate file"), "{err}");
        let bad = root.join("Bad.vst3");
        std::fs::write(&bad, b"not a plugin").unwrap();
        let err = match factory(&bad) {
            Err(e) => e,
            Ok(_) => panic!("factory loaded junk"),
        };
        assert!(err.contains("Could not load the plugin"), "{err}");
        assert!(scan(&missing).is_err());
        assert!(scan(&bad).is_err());
        let info = PluginInfo { name: "Missing".into(), file: missing.to_string_lossy().into_owned(), ..Default::default() };
        let err = match load(&info, 48000.0, 128) {
            Err(e) => e,
            Ok(_) => panic!("load accepted a missing file"),
        };
        assert!(err.contains("Could not locate file"), "{err}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn audio_classes_are_selected_by_id_or_when_only_one_exists() {
        let audio = ClassEntry { cid: [1; 16], category: AUDIO_CLASS.into(), name: "A".into(), ..Default::default() };
        let other = ClassEntry { cid: [2; 16], category: "Component Controller Class".into(), ..Default::default() };
        assert!(is_audio_class(&audio));
        assert!(!is_audio_class(&other));
        let b = ClassEntry { cid: [2; 16], category: AUDIO_CLASS.into(), name: "B".into(), ..Default::default() };
        let pair = [audio, b];
        assert_eq!(select_class(&pair, Some([2; 16])).map(|c| c.name.as_str()), Some("B"));
        assert_eq!(select_class(&pair, Some([1; 16])).map(|c| c.name.as_str()), Some("A"));
        assert!(select_class(&pair, Some([3; 16])).is_none());
        assert!(select_class(&pair, None).is_none());
        let single = [ClassEntry { cid: [1; 16], category: AUDIO_CLASS.into(), name: "Only".into(), ..Default::default() }];
        assert_eq!(select_class(&single, Some([9; 16])).map(|c| c.name.as_str()), Some("Only"));
        assert_eq!(select_class(&single, None).map(|c| c.name.as_str()), Some("Only"));
        assert!(select_class(&[], Some([1; 16])).is_none());
    }

    #[test]
    fn sample_size_check_accepts_ok_and_reports_other_codes() {
        assert_eq!(check_sample_size(OK), Ok(()));
        let message = "The plugin can't process 32-bit audio.";
        assert_eq!(check_sample_size(1), Err(message.into()));
        assert_eq!(check_sample_size(0x8000_4001u32 as i32), Err(message.into()));
    }

    static COMPONENT_TERMINATED: AtomicUsize = AtomicUsize::new(0);
    static COMPONENT_RELEASED: AtomicUsize = AtomicUsize::new(0);
    static PROCESSOR_RELEASED: AtomicUsize = AtomicUsize::new(0);
    static HANDLER_RELEASED: AtomicUsize = AtomicUsize::new(0);

    #[repr(C)]
    struct FakeCom {
        vtbl: *const c_void,
    }

    unsafe extern "system" fn comp_qi(_: *mut c_void, _: *const Tuid, out: *mut *mut c_void) -> TResult {
        if !out.is_null() {
            *out = null_mut();
        }
        NO_INTERFACE
    }
    unsafe extern "system" fn comp_add_ref(_: *mut c_void) -> u32 { 2 }
    unsafe extern "system" fn comp_release(_: *mut c_void) -> u32 {
        COMPONENT_RELEASED.fetch_add(1, Relaxed);
        0
    }
    unsafe extern "system" fn comp_terminate(_: *mut c_void) -> TResult {
        COMPONENT_TERMINATED.fetch_add(1, Relaxed);
        OK
    }
    unsafe extern "system" fn comp_void2(_: *mut c_void, _: *mut c_void) -> TResult { OK }
    unsafe extern "system" fn comp_tuid(_: *mut c_void, _: *mut Tuid) -> TResult { OK }
    unsafe extern "system" fn comp_i32(_: *mut c_void, _: i32) -> TResult { OK }
    unsafe extern "system" fn comp_count(_: *mut c_void, _: i32, _: i32) -> i32 { 0 }
    unsafe extern "system" fn comp_businfo(_: *mut c_void, _: i32, _: i32, _: i32, _: *mut BusInfo) -> TResult { OK }
    unsafe extern "system" fn comp_three(_: *mut c_void, _: *mut c_void, _: *mut c_void) -> TResult { OK }
    unsafe extern "system" fn comp_activate(_: *mut c_void, _: i32, _: i32, _: i32, _: u8) -> TResult { OK }
    unsafe extern "system" fn comp_u8(_: *mut c_void, _: u8) -> TResult { OK }
    unsafe extern "system" fn unknown_qi(_: *mut c_void, _: *const Tuid, _: *mut *mut c_void) -> TResult { NO_INTERFACE }
    unsafe extern "system" fn unknown_add_ref(_: *mut c_void) -> u32 { 2 }
    unsafe extern "system" fn processor_release(_: *mut c_void) -> u32 {
        PROCESSOR_RELEASED.fetch_add(1, Relaxed);
        0
    }
    unsafe extern "system" fn handler_release(_: *mut c_void) -> u32 {
        HANDLER_RELEASED.fetch_add(1, Relaxed);
        0
    }

    static COMPONENT_VTBL: ComponentVtbl = ComponentVtbl {
        query_interface: comp_qi,
        add_ref: comp_add_ref,
        release: comp_release,
        initialize: comp_void2,
        terminate: comp_terminate,
        get_controller_class_id: comp_tuid,
        set_io_mode: comp_i32,
        get_bus_count: comp_count,
        get_bus_info: comp_businfo,
        get_routing_info: comp_three,
        activate_bus: comp_activate,
        set_active: comp_u8,
        set_state: comp_void2,
        get_state: comp_void2,
    };
    static PROCESSOR_VTBL: UnknownVtbl =
        UnknownVtbl { query_interface: unknown_qi, add_ref: unknown_add_ref, release: processor_release };
    static HANDLER_VTBL: UnknownVtbl =
        UnknownVtbl { query_interface: unknown_qi, add_ref: unknown_add_ref, release: handler_release };

    #[test]
    fn instance_drop_terminates_releases_and_disconnects_its_objects() {
        COMPONENT_TERMINATED.store(0, Relaxed);
        COMPONENT_RELEASED.store(0, Relaxed);
        PROCESSOR_RELEASED.store(0, Relaxed);
        HANDLER_RELEASED.store(0, Relaxed);
        let comp = FakeCom { vtbl: &COMPONENT_VTBL as *const ComponentVtbl as *const c_void };
        let proc = FakeCom { vtbl: &PROCESSOR_VTBL as *const UnknownVtbl as *const c_void };
        let handler = FakeCom { vtbl: &HANDLER_VTBL as *const UnknownVtbl as *const c_void };
        let instance = Instance {
            component: unsafe { Com::from_raw(&comp as *const FakeCom as *mut c_void) }.unwrap(),
            processor: unsafe { Com::from_raw(&proc as *const FakeCom as *mut c_void) }.unwrap(),
            controller: None,
            separate: false,
            links: None,
            handler: &handler as *const FakeCom as *mut c_void,
            active: AtomicBool::new(false),
            latency_samples: AtomicU32::new(0),
        };
        drop(instance);
        assert_eq!(COMPONENT_TERMINATED.load(Relaxed), 1);
        assert_eq!(COMPONENT_RELEASED.load(Relaxed), 1);
        assert_eq!(PROCESSOR_RELEASED.load(Relaxed), 1);
        assert_eq!(HANDLER_RELEASED.load(Relaxed), 1);
    }

    #[test]
    #[ignore = "requires FabFilter Pro-L 2, with PRO_L_VST3 pointing to the installed plug-in"]
    fn pro_l_reported_delay_matches_the_rendered_impulse_after_live_edits() {
        let path = PathBuf::from(std::env::var_os("PRO_L_VST3").expect("set PRO_L_VST3"));
        let info = scan(&path).unwrap().remove(0);
        let rate = 48000.0;
        let frames = 256;
        let mut plugin = load(&info, rate, frames).unwrap();
        let param = |name: &str| (0..plugin.ui.num_params()).find(|&i| plugin.ui.param_name(i).eq_ignore_ascii_case(name)).expect(name);
        let lookahead = param("Lookahead");
        let true_peak = param("True Peak Limiting");
        let style = param("Style");
        let mut transport = Transport { sample_rate: rate, playing: true, tempo: 120.0, sample_pos: 0, num: 4, den: 4 };
        let mut input = vec![0.0; frames];
        let inputs = vec![input.as_ptr(); plugin.ins];
        let mut output = vec![vec![0.0; frames]; plugin.outs];
        let outputs: Vec<_> = output.iter_mut().map(|ch| ch.as_mut_ptr()).collect();

        plugin.ui.set_param(style, 5.0 / 7.0); // Modern
        plugin.ui.set_param(true_peak, 1.0);
        let mut check = |param, value| {
            plugin.ui.set_param(param, value);
            let end = Instant::now() + Duration::from_millis(750);
            while Instant::now() < end {
                unsafe {
                    let mut msg: MSG = zeroed();
                    while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                plugin.proc_.process(&ProcessArgs { inputs: &inputs, outputs: &outputs, frames, midi_in: &[], transport: &transport });
                transport.sample_pos += frames as i64;
                plugin.ui.idle();
                std::thread::sleep(Duration::from_millis(5));
            }
            let reported = plugin.ui.latency() as usize;
            let mut peak = (0.0, 0);
            for block in 0..48 {
                input[0] = if block == 0 { 0.1 } else { 0.0 };
                plugin.proc_.process(&ProcessArgs { inputs: &inputs, outputs: &outputs, frames, midi_in: &[], transport: &transport });
                transport.sample_pos += frames as i64;
                for (i, sample) in output[0].iter().enumerate() {
                    if sample.abs() > peak.0 {
                        peak = (sample.abs(), block * frames + i);
                    }
                }
            }
            eprintln!("{} {}: reported {reported}, impulse peak at {} samples", plugin.ui.param_name(param), plugin.ui.param_text(param), peak.1);
            assert!(peak.0 > 0.001);
            assert_eq!(reported, peak.1);
            reported
        };
        // Lookahead can use delay the current style already has. Check actual audio at both extremes.
        check(lookahead, 0.0);
        let modern = check(lookahead, 1.0);
        let transparent = check(style, 0.0);
        assert!(transparent < modern);
        let peak_off = check(true_peak, 0.0);
        assert!(peak_off < transparent);
        assert_eq!(check(true_peak, 1.0), transparent);
    }
}
