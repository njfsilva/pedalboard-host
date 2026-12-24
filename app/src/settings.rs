//! Application settings (Misc Settings keys from 0x140081dc0 / 0x140085980), stored as JSON.

use crate::plugins::PluginInfo;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppCommand {
    NextPatch,
    PreviousPatch,
    PlayPause,
    ReturnToZero,
    TapTempo,
}

/// Older rebuilds stored five application commands in settings.json.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AppMapping {
    pub osc: bool,
    pub cc: u8,
    pub channel: u8,
    pub address: String,
    pub command: AppCommand,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct AudioConfig {
    /// Output system. Older settings use it for both directions.
    pub backend: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub input_backend: String,
    pub device: String,
    pub input_device: String,
    pub sample_rate: f64,
    pub buffer_size: u32,
    pub input_channels: Vec<u32>,
    pub output_channels: Vec<u32>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        AudioConfig {
            backend: "Windows Audio".into(),
            input_backend: String::new(),
            device: String::new(),
            input_device: String::new(),
            sample_rate: 0.0,
            buffer_size: 0,
            input_channels: vec![0, 1],
            output_channels: vec![0, 1],
        }
    }
}

impl AudioConfig {
    pub fn output_asio(&self) -> bool {
        self.backend == "ASIO"
    }

    pub fn input_asio(&self) -> bool {
        if self.input_backend.is_empty() { self.output_asio() } else { self.input_backend == "ASIO" }
    }

    pub fn set_systems(&mut self, input_asio: bool, output_asio: bool) {
        let old_input = self.input_asio();
        let old_output = self.output_asio();
        if old_input && old_output && input_asio && !output_asio {
            self.input_device = self.device.clone();
        } else if old_input != input_asio {
            self.input_device.clear();
        }
        if old_output != output_asio {
            self.device = if old_input && input_asio && output_asio {
                self.input_device.clone()
            } else {
                String::new()
            };
        }
        if input_asio && output_asio {
            self.input_device.clear();
        }
        self.backend = if output_asio { "ASIO" } else { "Windows Audio" }.into();
        self.input_backend = if input_asio == output_asio { "" } else if input_asio { "ASIO" } else { "Windows Audio" }.into();
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub loop_patches: bool,
    pub windows_on_top: bool,
    pub ignore_pin_names: bool,
    pub midi_program_change: bool,
    pub mmc_transport: bool,
    // Old settings saved false even when the tray preference had never been touched.
    #[serde(default)]
    tray_settings_version: u8,
    pub use_tray_icon: bool,
    pub start_in_tray: bool,
    pub fixed_size_windows: bool,
    pub pdl_audio_settings: bool,
    pub auto_mappings_window: bool,
    pub osc_port: u16,
    /// Empty for a one-to-one connection.
    pub osc_multicast: String,
    pub audio_input: bool,
    pub midi_input: bool,
    pub osc_input: bool,
    pub audio: AudioConfig,
    pub midi_inputs: Vec<String>,
    pub plugins: Vec<PluginInfo>,
    pub vst2_folders: Vec<String>,
    pub vst3_folders: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub app_mappings: Vec<AppMapping>,
    pub colour_scheme: String,
    pub last_file: String,
    /// Sound files opened or saved by the File Player and Audio Recorder, newest first.
    #[serde(default)]
    pub recent_sounds: Vec<String>,
}

impl Default for Settings {
    /// The original defaults, with the tray icon enabled for the rebuilt host.
    fn default() -> Self {
        Settings {
            loop_patches: true,
            windows_on_top: false,
            ignore_pin_names: false,
            midi_program_change: false,
            mmc_transport: false,
            tray_settings_version: 1,
            use_tray_icon: true,
            start_in_tray: false,
            fixed_size_windows: true,
            pdl_audio_settings: false,
            auto_mappings_window: true,
            osc_port: 5678,
            osc_multicast: String::new(),
            audio_input: true,
            midi_input: true,
            osc_input: true,
            audio: AudioConfig::default(),
            midi_inputs: Vec::new(),
            plugins: Vec::new(),
            vst2_folders: vec![
                r"C:\Program Files\VSTPlugins".into(),
                r"C:\Program Files\Steinberg\VSTPlugins".into(),
                r"C:\Program Files\Common Files\VST2".into(),
                r"C:\Program Files\Common Files\Steinberg\VST2".into(),
            ],
            vst3_folders: vec![r"C:\Program Files\Common Files\VST3".into()],
            app_mappings: Vec::new(),
            colour_scheme: "default".into(),
            last_file: String::new(),
            recent_sounds: Vec::new(),
        }
    }
}

#[cfg(test)]
thread_local! {
    static DIR_OVERRIDE: std::cell::RefCell<Option<PathBuf>> = std::cell::RefCell::new(None);
}

/// Points `dir()` at a throwaway folder for one test thread and cleans it up on drop.
#[cfg(test)]
struct DirOverride {
    previous: Option<PathBuf>,
    directory: PathBuf,
}

#[cfg(test)]
impl DirOverride {
    fn set(directory: PathBuf) -> Self {
        let previous = DIR_OVERRIDE.with(|slot| slot.replace(Some(directory.clone())));
        DirOverride { previous, directory }
    }
}

#[cfg(test)]
impl Drop for DirOverride {
    fn drop(&mut self) {
        DIR_OVERRIDE.with(|slot| *slot.borrow_mut() = self.previous.take());
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

pub fn dir() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = DIR_OVERRIDE.with(|slot| slot.borrow().clone()) {
        return path;
    }
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("PedalboardHost")
}

impl Settings {
    fn from_json(text: &str) -> serde_json::Result<Self> {
        let document: serde_json::Value = serde_json::from_str(text)?;
        let old_icon_enabled = document.get("use_tray_icon").and_then(|v| v.as_bool()).unwrap_or(false);
        let mut settings: Self = serde_json::from_value(document)?;
        if settings.tray_settings_version == 0 {
            settings.start_in_tray &= old_icon_enabled;
            settings.use_tray_icon = true;
            settings.tray_settings_version = 1;
        }
        Ok(settings)
    }

    pub fn load() -> Settings {
        std::fs::read_to_string(dir().join("settings.json"))
            .ok()
            .and_then(|t| Self::from_json(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let d = dir();
        let _ = std::fs::create_dir_all(&d);
        if let Ok(t) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(d.join("settings.json"), t);
        }
    }
}

/// Newest-first list the File Player and Recorder menus share. The original's file row shows
/// "(no recently selected files)" when the list is empty (0x140424478). How many it keeps was
/// not in the program text, so this keeps 10 (estimated).
const RECENT_KEEP: usize = 10;
static RECENT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static RECENT_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn publish_recent(files: &[String]) {
    if let Ok(mut g) = RECENT.lock() {
        *g = files.iter().take(RECENT_KEEP).cloned().collect();
    }
}

pub fn recent_sounds() -> Vec<String> {
    RECENT.lock().map(|g| g.clone()).unwrap_or_default()
}

fn push_recent(list: &mut Vec<String>, path: &str, keep: usize) {
    let path = path.trim();
    if path.is_empty() {
        return;
    }
    list.retain(|p| p != path);
    list.insert(0, path.to_string());
    list.truncate(keep);
}

pub fn remember_sound(path: &str) {
    let path = path.trim();
    if path.is_empty() {
        return;
    }
    if let Ok(mut g) = RECENT.lock() {
        push_recent(&mut g, path, RECENT_KEEP);
    }
    RECENT_DIRTY.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn take_recent() -> Option<Vec<String>> {
    if !RECENT_DIRTY.swap(false, std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    Some(recent_sounds())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_enables_the_icon_once_and_remembers_later_choices() {
        let mut settings = Settings::from_json(r#"{"use_tray_icon":false,"start_in_tray":true,"osc_port":7777}"#).unwrap();
        assert!(settings.use_tray_icon && !settings.start_in_tray);
        assert_eq!(settings.osc_port, 7777);
        settings.use_tray_icon = false;
        assert!(!Settings::from_json(&serde_json::to_string(&settings).unwrap()).unwrap().use_tray_icon);
        let hidden = Settings::from_json(r#"{"use_tray_icon":true,"start_in_tray":true}"#).unwrap();
        assert!(hidden.use_tray_icon && hidden.start_in_tray);
        assert!(!Settings::from_json(r#"{"start_in_tray":true}"#).unwrap().start_in_tray);
        assert!(Settings::default().use_tray_icon);
        assert!(Settings::from_json("{}").unwrap().use_tray_icon);
    }

    #[test]
    fn defaults_and_json_round_trips_match_the_original() {
        let d = Settings::default();
        assert!(d.loop_patches && d.use_tray_icon && !d.start_in_tray && d.fixed_size_windows && d.auto_mappings_window);
        assert!(!d.midi_program_change && !d.mmc_transport && !d.pdl_audio_settings && !d.ignore_pin_names && !d.windows_on_top);
        assert!(d.audio_input && d.midi_input && d.osc_input);
        assert_eq!(d.osc_port, 5678);
        assert_eq!(d.colour_scheme, "default");
        assert_eq!(d.vst3_folders, vec![r"C:\Program Files\Common Files\VST3".to_string()]);
        assert_eq!(d.vst2_folders.len(), 4);
        assert!(d.app_mappings.is_empty() && d.recent_sounds.is_empty());
        let json = serde_json::to_string(&d).unwrap();
        assert!(!json.contains("app_mappings"), "empty application mappings are left out");
        assert!(!json.contains("input_backend"), "empty input_backend is left out");
        assert_eq!(Settings::from_json(&json).unwrap(), d);

        let old = Settings::from_json(r#"{"loop_patches":false,"osc_port":6123,"vst2_folders":["D:\\VST"],"unknown_future_key":1}"#).unwrap();
        assert!(!old.loop_patches);
        assert_eq!(old.osc_port, 6123);
        assert_eq!(old.vst2_folders, vec![r"D:\VST"]);
        assert!(old.use_tray_icon, "missing newer fields take defaults");
        assert!(old.recent_sounds.is_empty());
        assert!(Settings::from_json("not json").is_err());
        assert!(Settings::from_json("123").is_err());
    }

    #[test]
    fn audio_system_switching_keeps_devices_on_the_right_side() {
        let mut cfg = AudioConfig::default();
        assert!(!cfg.output_asio() && !cfg.input_asio());
        assert_eq!(cfg.input_channels, vec![0, 1]);
        assert_eq!(cfg.output_channels, vec![0, 1]);
        assert_eq!(cfg.sample_rate, 0.0);
        assert_eq!(cfg.buffer_size, 0);

        // An empty input_backend follows the output system.
        cfg.backend = "ASIO".into();
        assert!(cfg.output_asio() && cfg.input_asio());
        cfg.input_backend = "Windows Audio".into();
        assert!(cfg.output_asio() && !cfg.input_asio());
        cfg.input_backend.clear();
        assert!(cfg.input_asio());

        // Both ASIO -> ASIO input / WASAPI output moves the chosen driver to the input side.
        cfg.device = "Interface".into();
        cfg.set_systems(true, false);
        assert_eq!((cfg.input_device.as_str(), cfg.device.as_str()), ("Interface", ""));
        assert_eq!((cfg.backend.as_str(), cfg.input_backend.as_str()), ("Windows Audio", "ASIO"));

        // Changing the input system clears only the input device.
        cfg.set_systems(false, false);
        assert_eq!(cfg.input_device, "");
        assert_eq!(cfg.input_backend, "");
        let mut w = AudioConfig::default();
        w.device = "Speakers".into();
        w.set_systems(true, false);
        assert_eq!((w.input_device.as_str(), w.device.as_str()), ("", "Speakers"));
        assert_eq!((w.backend.as_str(), w.input_backend.as_str()), ("Windows Audio", "ASIO"));

        // Changing the output system clears the output device.
        w.set_systems(true, true);
        assert_eq!((w.input_device.as_str(), w.backend.as_str(), w.input_backend.as_str()), ("", "ASIO", ""));

        // Unknown backend strings count as Windows Audio; input_backend still decides the input.
        let mut u = AudioConfig { backend: "DirectSound".into(), ..Default::default() };
        assert!(!u.output_asio() && !u.input_asio());
        u.input_backend = "ASIO".into();
        assert!(u.input_asio());
    }

    #[test]
    fn recent_sound_entries_are_trimmed_deduped_newest_first_and_capped() {
        let mut list = vec!["old.wav".to_string()];
        push_recent(&mut list, "  ", 3);
        assert_eq!(list, ["old.wav"]);
        push_recent(&mut list, " /a.wav ", 3);
        push_recent(&mut list, "/b.wav", 3);
        push_recent(&mut list, "/c.wav", 3);
        assert_eq!(list, ["/c.wav", "/b.wav", "/a.wav"]);
        // Picking an existing entry moves it to the front without duplicating it.
        push_recent(&mut list, "/a.wav", 3);
        assert_eq!(list, ["/a.wav", "/c.wav", "/b.wav"]);
        push_recent(&mut list, "/d.wav", 3);
        assert_eq!(list, ["/d.wav", "/a.wav", "/c.wav"]);
        push_recent(&mut list, "/e.wav", 0);
        assert!(list.is_empty());
    }

    #[test]
    fn settings_directory_ends_with_pedalboard_host() {
        let path = dir();
        assert_eq!(path.file_name(), Some(std::ffi::OsStr::new("PedalboardHost")));
        assert!(path.parent().is_some(), "the settings folder lives under a base directory");
    }

    #[test]
    fn save_writes_settings_and_load_reads_them_back() {
        let temp = std::env::temp_dir().join(format!("pedalboard-settings-round-trip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        let _guard = DirOverride::set(temp.clone());
        assert_eq!(dir(), temp, "the test override redirects the settings folder");

        assert_eq!(Settings::load(), Settings::default(), "a missing settings file loads defaults");
        let mut expected = Settings::default();
        expected.osc_port = 4321;
        expected.colour_scheme = "midnight".into();
        expected.recent_sounds = vec![r"C:\Music\loop.wav".into()];
        expected.save();

        let file = temp.join("settings.json");
        assert!(file.is_file(), "save creates the settings directory and writes settings.json");
        let on_disk: Settings = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(on_disk, expected);
        assert_eq!(Settings::load(), expected);
    }

    struct RecentReset;

    impl Drop for RecentReset {
        fn drop(&mut self) {
            publish_recent(&[]);
            let _ = take_recent();
        }
    }

    fn reset_recent() -> RecentReset {
        publish_recent(&[]);
        let _ = take_recent();
        RecentReset
    }

    #[test]
    fn recent_sounds_globals_publish_remember_and_take_once() {
        let _reset = reset_recent();
        assert!(recent_sounds().is_empty());
        assert_eq!(take_recent(), None, "nothing is pending after a clean reset");

        let twelve: Vec<String> = (1..=12).map(|i| format!(r"C:\sounds\{i}.wav")).collect();
        publish_recent(&twelve);
        assert_eq!(recent_sounds(), twelve[..10].to_vec());
        assert_eq!(take_recent(), None, "publishing a loaded list does not mark it pending");

        publish_recent(&[r"C:\only.wav".to_string()]);
        assert_eq!(recent_sounds(), vec![r"C:\only.wav".to_string()]);

        publish_recent(&[]);
        remember_sound("   ");
        assert!(recent_sounds().is_empty(), "blank paths are ignored");
        assert_eq!(take_recent(), None, "blank paths do not mark the list pending");

        remember_sound(r"  C:\a.wav  ");
        assert_eq!(recent_sounds(), vec![r"C:\a.wav".to_string()]);
        assert_eq!(take_recent(), Some(vec![r"C:\a.wav".to_string()]));
        assert_eq!(take_recent(), None, "the pending list is handed out only once");

        for i in 2..=11 {
            remember_sound(&format!(r"C:\{i}.wav"));
        }
        remember_sound(r"C:\5.wav");
        let expected: Vec<String> = [
            r"C:\5.wav",
            r"C:\11.wav",
            r"C:\10.wav",
            r"C:\9.wav",
            r"C:\8.wav",
            r"C:\7.wav",
            r"C:\6.wav",
            r"C:\4.wav",
            r"C:\3.wav",
            r"C:\2.wav",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(recent_sounds(), expected);
        assert_eq!(take_recent(), Some(expected));
        assert_eq!(take_recent(), None);

        publish_recent(&[]);
        assert!(recent_sounds().is_empty());
    }
}
