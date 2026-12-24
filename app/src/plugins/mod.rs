//! Plugin hosting: the shared plugin description, the UI-side handle, loading and scanning.
//!
//! Scanning runs each file in a short-lived child process (`--scan-plugin <file>`), so a plugin
//! that crashes or hangs while being examined can't take the host down with it.

pub mod editor;
pub mod vst2;
pub mod vst3;

use crate::engine::Processor;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// One plugin as listed in the Plugin List and saved in patch files (JUCE `PluginDescription`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct PluginInfo {
    pub name: String,
    /// "VST", "VST3" or "Internal".
    pub format: String,
    pub category: String,
    pub manufacturer: String,
    pub version: String,
    pub file: String,
    /// VST: the unique id in hex. VST3: the 32-digit class id.
    pub uid: String,
    pub is_instrument: bool,
    pub num_inputs: u32,
    pub num_outputs: u32,
}

impl PluginInfo {
    pub fn same_plugin(&self, o: &PluginInfo) -> bool {
        self.format.eq_ignore_ascii_case(&o.format)
            && self.uid.eq_ignore_ascii_case(&o.uid)
            && (self.file.eq_ignore_ascii_case(&o.file) || file_name(&self.file).eq_ignore_ascii_case(&file_name(&o.file)))
    }

    /// The heading the plugin appears under in the add-processor menu.
    pub fn menu_category(&self) -> String {
        let c = self.category.split('|').next().unwrap_or("").trim();
        if c.is_empty() {
            if self.is_instrument { "Instrument".into() } else { "Effect".into() }
        } else {
            c.to_string()
        }
    }
}

pub fn file_name(f: &str) -> String {
    Path::new(f).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

/// The UI-thread side of a loaded plugin. Parameter indices are 0-based; the processor side
/// receives the same indices from MIDI/OSC mappings.
pub trait PluginUi {
    fn name(&self) -> String;
    fn num_params(&self) -> i32;
    fn param_name(&self, i: i32) -> String;
    fn param_value(&self, i: i32) -> f32;
    /// The plugin's own text for the parameter's current value (what the generic editor shows).
    fn param_text(&self, i: i32) -> String;
    fn set_param(&mut self, i: i32, v: f32);
    fn num_programs(&self) -> i32;
    fn program(&self) -> i32;
    fn set_program(&mut self, i: i32);
    /// Some banks restore their own current slot. Align it with the patch's selection.
    fn select_program_after_state(&mut self, i: i32) {
        self.set_program(i);
    }
    fn program_name(&self, i: i32) -> String;
    fn get_state(&mut self) -> Vec<u8>;
    fn set_state(&mut self, data: &[u8]) -> bool;
    /// The current program as an .fxp file's contents (JUCE's getCurrentProgramStateInformation).
    fn program_state(&mut self) -> Vec<u8> {
        self.get_state()
    }
    /// Renames a program; plugins that can't rename programs ignore it.
    fn rename_program(&mut self, _i: i32, _name: &str) {}
    /// The native window the plugin's editor is open in.
    fn editor_window(&self) -> Option<&editor::EditorWindow> {
        None
    }
    fn has_editor(&self) -> bool;
    fn open_editor(&mut self, owner: isize, on_top: bool, fixed_size: bool) -> Result<(), String>;
    fn editor_open(&self) -> bool;
    fn close_editor(&mut self);
    fn set_editor_on_top(&mut self, _on: bool) {}
    /// Services the editor and returns true when the latency display needs refreshing.
    fn idle(&mut self) -> bool;
    fn latency(&self) -> u32;
    /// The plugin's own label for an input channel, empty when it supplies none. The original
    /// asks AudioProcessor::getInputChannelName (vtable slot 0x30) unless IgnorePinNames is on
    /// (box layout 0x140073d10).
    fn input_name(&self, _i: i32) -> String {
        String::new()
    }
    /// The plugin's own label for an output channel, empty when it supplies none
    /// (AudioProcessor::getOutputChannelName, vtable slot 0x38, 0x140073d10).
    fn output_name(&self, _i: i32) -> String {
        String::new()
    }
}

pub struct Loaded {
    pub ui: Box<dyn PluginUi>,
    pub proc_: Box<dyn Processor>,
    pub ins: usize,
    pub outs: usize,
}

/// Loads and starts a plugin on the UI thread, ready for `sample_rate`/`block`.
pub fn instantiate(info: &PluginInfo, sample_rate: f64, block: usize) -> Result<Loaded, String> {
    if !Path::new(&info.file).exists() {
        return Err(format!("Could not locate file: {}", info.file));
    }
    let block = block.max(16);
    match info.format.as_str() {
        "VST3" => vst3::load(info, sample_rate, block),
        "VST" => vst2::load(info, sample_rate, block),
        f => Err(format!("Unsupported plugin format: {f}")),
    }
}

fn is_vst3(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("vst3"))
}

/// Examines one file in this process (used by the `--scan-plugin` child).
pub fn scan_file(path: &Path) -> Result<Vec<PluginInfo>, String> {
    if is_vst3(path) {
        vst3::scan(path)
    } else {
        vst2::scan(path)
    }
}

const MARK: &str = "@@PEDALBOARD-SCAN@@";

fn scan_child_line(path: &str) -> String {
    let r = scan_file(Path::new(path));
    let text = serde_json::to_string(&r).unwrap_or_else(|_| "{\"Err\":\"encoding\"}".into());
    format!("{MARK}{text}")
}

/// Entry point of the `--scan-plugin <file>` child process.
#[mutants::skip]
// Writes one marker line to the child process's stdout; scan_child_line and child_result are tested.
pub fn scan_child_main(path: &str) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{}", scan_child_line(path));
    let _ = out.flush();
}

/// All plugin files under the given folders: `*.dll` for VST, `*.vst3` (file or bundle) for VST3.
pub fn candidates(vst2: &[String], vst3: &[String]) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: u32, want_vst3: bool, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for p in entries {
            let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            if want_vst3 && ext == "vst3" {
                out.push(p);
            } else if p.is_dir() {
                if depth < 8 && ext != "vst3" {
                    walk(&p, depth + 1, want_vst3, out);
                }
            } else if !want_vst3 && ext == "dll" {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    for d in vst2 {
        walk(Path::new(d), 0, false, &mut out);
    }
    for d in vst3 {
        walk(Path::new(d), 0, true, &mut out);
    }
    out.dedup();
    out
}

pub enum ScanMsg {
    /// (file, index, total)
    Scanning(String, usize, usize),
    Found(Vec<PluginInfo>),
    Failed(String, String),
    Done,
}

pub struct Scan {
    pub rx: mpsc::Receiver<ScanMsg>,
    pub cancel: Arc<AtomicBool>,
}

pub fn start_scan(files: Vec<PathBuf>, repaint: impl Fn() + Send + 'static) -> Scan {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        let total = files.len();
        for (i, f) in files.iter().enumerate() {
            if c.load(Ordering::Relaxed) {
                break;
            }
            let _ = tx.send(ScanMsg::Scanning(f.display().to_string(), i, total));
            repaint();
            match scan_in_child(f) {
                Ok(list) => {
                    let _ = tx.send(ScanMsg::Found(list));
                }
                Err(e) => {
                    let _ = tx.send(ScanMsg::Failed(f.display().to_string(), e));
                }
            }
        }
        let _ = tx.send(ScanMsg::Done);
        repaint();
    });
    Scan { rx, cancel }
}

#[derive(Debug, PartialEq)]
enum ChildPoll {
    Exited,
    Running,
    TimedOut,
    Failed,
}

fn poll_child(status: Result<Option<()>, ()>, elapsed: Duration, timeout: Duration) -> ChildPoll {
    match status {
        Ok(Some(())) => ChildPoll::Exited,
        Ok(None) if elapsed > timeout => ChildPoll::TimedOut,
        Ok(None) => ChildPoll::Running,
        Err(()) => ChildPoll::Failed,
    }
}

fn child_result(text: &str, timed_out: bool) -> Result<Vec<PluginInfo>, String> {
    if let Some(line) = text.lines().rev().find_map(|l| l.find(MARK).map(|i| &l[i + MARK.len()..])) {
        return serde_json::from_str::<Result<Vec<PluginInfo>, String>>(line.trim()).map_err(|e| e.to_string())?;
    }
    Err(if timed_out { "The plugin took too long to load.".into() } else { "The plugin crashed while being examined.".into() })
}

const SCAN_TIMEOUT: Duration = Duration::from_secs(20);

fn scan_child_command(exe: &Path, path: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.arg("--scan-plugin").arg(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

#[mutants::skip]
// Spawns the host executable as the scanner child; process I/O and timeout are tested through
// scan_child_output_with_timeout with injected commands.
fn scan_in_child(path: &Path) -> Result<Vec<PluginInfo>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = scan_child_command(&exe, path);
    scan_child_output(&mut cmd)
}

fn scan_child_output(cmd: &mut Command) -> Result<Vec<PluginInfo>, String> {
    scan_child_output_with_timeout(cmd, SCAN_TIMEOUT)
}

fn scan_child_output_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<Vec<PluginInfo>, String> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().ok_or("no output")?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let started = Instant::now();
    let mut timed_out = false;
    loop {
        let status = child.try_wait().map(|o| o.map(|_| ())).map_err(|_| ());
        match poll_child(status, started.elapsed(), timeout) {
            ChildPoll::Exited | ChildPoll::Failed => break,
            ChildPoll::TimedOut => {
                let _ = child.kill();
                let _ = child.wait();
                timed_out = true;
                break;
            }
            ChildPoll::Running => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    let text = reader.join().unwrap_or_default();
    child_result(&text, timed_out)
}

/// Reads a NUL-terminated byte string written by a plugin.
pub(crate) fn c_text(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmp_dir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "pedalhost-plugins-test-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn info(format: &str, uid: &str, file: &str) -> PluginInfo {
        PluginInfo { name: "p".into(), format: format.into(), uid: uid.into(), file: file.into(), ..Default::default() }
    }

    struct FakeUi {
        state: Vec<u8>,
        program: i32,
        renamed: Option<(i32, String)>,
    }

    impl PluginUi for FakeUi {
        fn name(&self) -> String { "Fake".into() }
        fn num_params(&self) -> i32 { 1 }
        fn param_name(&self, _i: i32) -> String { "P".into() }
        fn param_value(&self, _i: i32) -> f32 { 0.0 }
        fn param_text(&self, _i: i32) -> String { String::new() }
        fn set_param(&mut self, _i: i32, _v: f32) {}
        fn num_programs(&self) -> i32 { 2 }
        fn program(&self) -> i32 { self.program }
        fn set_program(&mut self, i: i32) { self.program = i; }
        fn program_name(&self, _i: i32) -> String { "Init".into() }
        fn get_state(&mut self) -> Vec<u8> { self.state.clone() }
        fn set_state(&mut self, data: &[u8]) -> bool { self.state = data.to_vec(); true }
        fn rename_program(&mut self, i: i32, name: &str) { self.renamed = Some((i, name.to_string())); }
        fn has_editor(&self) -> bool { false }
        fn open_editor(&mut self, _owner: isize, _on_top: bool, _fixed_size: bool) -> Result<(), String> { Err("no editor".into()) }
        fn editor_open(&self) -> bool { false }
        fn close_editor(&mut self) {}
        fn idle(&mut self) -> bool { false }
        fn latency(&self) -> u32 { 0 }
    }

    #[test]
    fn plugin_ui_defaults_delegate_state_and_report_no_editor_or_channel_names() {
        let mut ui = FakeUi { state: vec![9, 8], program: 1, renamed: None };
        assert_eq!(ui.program_state(), vec![9, 8]);
        ui.set_state(&[7, 6]);
        assert_eq!(ui.program_state(), vec![7, 6]);

        ui.select_program_after_state(0);
        assert_eq!(ui.program(), 0);

        assert!(ui.editor_window().is_none());
        assert_eq!(ui.input_name(0), "");
        assert_eq!(ui.output_name(3), "");
        ui.set_editor_on_top(true);
        ui.rename_program(1, "Lead");
        assert_eq!(ui.renamed, Some((1, "Lead".to_string())));
    }

    #[test]
    fn plugin_identity_matches_case_insensitively_and_by_file_name() {
        let a = info("VST", "ABC123", r"C:\Plugins\Comp.dll");
        let renamed = info("vst", "abc123", r"C:\Old Folder\COMP.DLL");
        assert!(a.same_plugin(&renamed));
        assert!(a.same_plugin(&a));
        // A different uid, format or file is a different plugin.
        assert!(!a.same_plugin(&info("VST", "ABC124", r"C:\Plugins\Comp.dll")));
        assert!(!a.same_plugin(&info("VST3", "ABC123", r"C:\Plugins\Comp.dll")));
        assert!(!a.same_plugin(&info("VST", "ABC123", r"C:\Plugins\Other.dll")));
    }

    #[test]
    fn menu_category_uses_the_first_sub_category_then_a_default() {
        let p = PluginInfo { category: "Fx|Dynamics|Compressor".into(), ..Default::default() };
        assert_eq!(p.menu_category(), "Fx");
        assert_eq!(PluginInfo { category: "  |Other".into(), ..Default::default() }.menu_category(), "Effect");
        assert_eq!(PluginInfo { category: String::new(), is_instrument: true, ..Default::default() }.menu_category(), "Instrument");
        assert_eq!(PluginInfo::default().menu_category(), "Effect");
        assert_eq!(PluginInfo { category: "Synth".into(), is_instrument: true, ..Default::default() }.menu_category(), "Synth");
    }

    #[test]
    fn file_names_and_nul_terminated_plugin_text_are_cleaned() {
        assert_eq!(file_name(r"C:\a\b\My Plugin.vst3"), "My Plugin.vst3");
        assert_eq!(file_name("plain.dll"), "plain.dll");
        assert_eq!(file_name(""), "");
        assert_eq!(c_text(b"hello\0junk"), "hello");
        assert_eq!(c_text(b"  no nul  "), "no nul");
        assert_eq!(c_text(b""), "");
        assert_eq!(c_text(&[0xC3, 0xA9, 0]), "é");
        assert_eq!(c_text(b"\0later"), "");
    }

    #[test]
    fn child_polling_times_out_only_after_the_deadline_and_other_states_win() {
        let timeout = Duration::from_secs(20);
        assert_eq!(poll_child(Ok(Some(())), Duration::from_secs(100), timeout), ChildPoll::Exited);
        assert_eq!(poll_child(Err(()), Duration::from_secs(100), timeout), ChildPoll::Failed);
        assert_eq!(poll_child(Ok(None), Duration::from_millis(19_999), timeout), ChildPoll::Running);
        assert_eq!(poll_child(Ok(None), timeout, timeout), ChildPoll::Running);
        assert_eq!(poll_child(Ok(None), Duration::from_millis(20_001), timeout), ChildPoll::TimedOut);
    }

    #[test]
    fn child_results_decode_the_last_marked_line_and_explain_missing_results() {
        let p = PluginInfo { name: "Synth".into(), format: "VST3".into(), uid: "abc".into(), file: r"C:\Plugins\Synth.vst3".into(), ..Default::default() };
        let ok_line = serde_json::to_string(&Ok::<Vec<PluginInfo>, String>(vec![p.clone()])).unwrap();
        let text = format!("noise {MARK}{ok_line}\n");
        assert_eq!(child_result(&text, false).unwrap(), vec![p.clone()]);

        let err_line = serde_json::to_string(&Err::<Vec<PluginInfo>, String>("broken".to_string())).unwrap();
        let text = format!("{MARK}{ok_line}\nnoise {MARK}{err_line}");
        assert_eq!(child_result(&text, false).unwrap_err(), "broken");

        assert!(child_result(&format!("{MARK}{{\"Ok\":["), false).is_err());
        assert_eq!(child_result("no marker", true).unwrap_err(), "The plugin took too long to load.");
        assert_eq!(child_result("", false).unwrap_err(), "The plugin crashed while being examined.");
    }

    #[cfg(windows)]
    #[test]
    fn child_commands_decode_marker_results_report_crashes_and_enforce_timeouts() {
        use std::os::windows::process::CommandExt;
        let dir = tmp_dir("scan-child");
        let plugin = info("VST3", "abc", r"C:\Plugins\Synth.vst3");
        let payload = dir.join("payload.txt");

        let ok_line = format!("{MARK}{}\r\n", serde_json::to_string(&Ok::<Vec<PluginInfo>, String>(vec![plugin.clone()])).unwrap());
        std::fs::write(&payload, ok_line).unwrap();
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").raw_arg(format!("type \"{}\"", payload.display()));
        assert_eq!(scan_child_output(&mut cmd).unwrap(), vec![plugin]);

        let err_line = format!("{MARK}{}\r\n", serde_json::to_string(&Err::<Vec<PluginInfo>, String>("broken".into())).unwrap());
        std::fs::write(&payload, err_line).unwrap();
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").raw_arg(format!("type \"{}\"", payload.display()));
        assert_eq!(scan_child_output(&mut cmd).unwrap_err(), "broken");

        let empty = dir.join("empty.txt");
        std::fs::write(&empty, "noise without a marker\n").unwrap();
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").raw_arg(format!("type \"{}\"", empty.display()));
        assert_eq!(scan_child_output(&mut cmd).unwrap_err(), "The plugin crashed while being examined.");

        let mut slow = Command::new("ping");
        slow.args(["-n", "10", "127.0.0.1"]);
        let started = Instant::now();
        assert_eq!(
            scan_child_output_with_timeout(&mut slow, Duration::from_millis(100)).unwrap_err(),
            "The plugin took too long to load."
        );
        assert!(started.elapsed() < Duration::from_secs(5), "timeout wait was not cut short");

        let built = scan_child_command(Path::new(r"C:\Host\pedalhost.exe"), Path::new(r"C:\Plugins\A.vst3"));
        assert_eq!(built.get_program(), "C:\\Host\\pedalhost.exe");
        assert_eq!(
            built.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            ["--scan-plugin", r"C:\Plugins\A.vst3"]
        );

        let path = dir.join("broken.dll");
        std::fs::write(&path, b"").unwrap();
        let line = scan_child_line(&path.display().to_string());
        assert!(line.starts_with(MARK), "{line}");
        let parsed: Result<Vec<PluginInfo>, String> = serde_json::from_str(line.strip_prefix(MARK).unwrap()).unwrap();
        assert!(parsed.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn scan_file_routes_by_extension_and_reports_broken_plugin_files() {
        let dir = tmp_dir("scan-file");
        let dll = dir.join("broken.DLL");
        let vst3 = dir.join("broken.VST3");
        std::fs::write(&dll, b"").unwrap();
        std::fs::write(&vst3, b"").unwrap();
        let e2 = scan_file(&dll).unwrap_err();
        assert!(e2.starts_with("Could not load "), "{e2}");
        let e3 = scan_file(&vst3).unwrap_err();
        assert!(e3.starts_with("Could not load the plugin:"), "{e3}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn candidate_walk_reaches_nested_folders_but_stops_after_eight_levels() {
        let root = tmp_dir("candidate-depth");
        let base = root.join("deep");
        let mut dir = base.clone();
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..9 {
            dir = dir.join(format!("d{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            if i == 1 {
                std::fs::write(dir.join("Shallow.dll"), b"").unwrap();
            }
        }
        std::fs::write(dir.join("TooDeep.dll"), b"").unwrap();

        let out = candidates(&[base.display().to_string()], &[]);
        let rel: Vec<String> = out.iter().map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(rel, ["deep/d0/d1/Shallow.dll"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn vst3_detection_and_missing_or_unknown_formats_are_reported() {
        assert!(is_vst3(Path::new("x.VST3")));
        assert!(is_vst3(Path::new(r"C:\Plugins\Amp.vst3")));
        assert!(!is_vst3(Path::new("x.dll")));
        assert!(!is_vst3(Path::new("vst3")));
        assert!(!is_vst3(Path::new("x.vst3.bak")));

        let dir = tmp_dir("instantiate");
        let missing = info("VST", "1", &dir.join("missing.dll").display().to_string());
        let e = match instantiate(&missing, 48000.0, 128) {
            Ok(_) => panic!("a missing file cannot load"),
            Err(e) => e,
        };
        assert!(e.starts_with("Could not locate file:"), "{e}");
        let path = dir.join("fake.dll");
        std::fs::write(&path, b"").unwrap();
        let unsupported = info("AU", "1", &path.display().to_string());
        let e = match instantiate(&unsupported, 48000.0, 0) {
            Ok(_) => panic!("an unsupported format must fail"),
            Err(e) => e,
        };
        assert_eq!(e, "Unsupported plugin format: AU");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn candidates_find_vst2_dlls_and_vst3_files_without_entering_bundles() {
        let root = tmp_dir("candidates");
        let vst2 = root.join("vst2");
        let vst3 = root.join("vst3");
        for d in [vst2.join("Sub"), vst2.join("Bundle.vst3"), vst3.join("Nested"), vst3.join("B.vst3").join("Contents").join("x86_64-win")] {
            std::fs::create_dir_all(&d).unwrap();
        }
        std::fs::write(vst2.join("Top.dll"), b"").unwrap();
        std::fs::write(vst2.join("Sub").join("Deep.DLL"), b"").unwrap();
        std::fs::write(vst2.join("not.dll.txt"), b"").unwrap();
        std::fs::write(vst2.join("Bundle.vst3").join("Inside.dll"), b"").unwrap();
        std::fs::write(vst2.join("Plugin.vst3"), b"").unwrap();
        std::fs::write(vst3.join("A.vst3"), b"").unwrap();
        std::fs::write(vst3.join("Nested").join("N.vst3"), b"").unwrap();
        std::fs::write(vst3.join("B.vst3").join("Contents").join("x86_64-win").join("B.vst3"), b"").unwrap();
        std::fs::write(vst3.join("B.vst3").join("Contents").join("x86_64-win").join("Ignored.dll"), b"").unwrap();

        let out = candidates(&[vst2.display().to_string(), root.join("missing").display().to_string()], &[vst3.display().to_string()]);
        let rel: Vec<String> = out.iter().map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(rel, [
            "vst2/Sub/Deep.DLL",
            "vst2/Top.dll",
            "vst3/A.vst3",
            "vst3/B.vst3",
            "vst3/Nested/N.vst3",
        ]);
        assert!(candidates(&[root.join("nope").display().to_string()], &[]).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}
