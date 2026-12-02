//! Files let go over the window. Over the board (PluginField::isInterestedInFileDrag 0x140079360,
//! filesDropped 0x140079a10), plugin files become processor boxes where they landed, each next
//! one 100 px further right and down, and sound files become File Players playing them. Patch
//! files the board doesn't take open as the document (MainPanel::isInterestedInFileDrag
//! 0x14003a670, filesDropped 0x14003a740).

use super::{App, Cmd};
use crate::builtins::{Kind, SOUND_TYPES};
use crate::graph::NodeKind;
use crate::plugins::{self, PluginInfo, Scan, ScanMsg};
use egui::{vec2, Order, Pos2, Rect, Ui};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;

/// Plugin files: the original takes ".dll" (0x140417370); VST3 files and bundles are the
/// rebuild's own.
const PLUGIN_TYPES: [&str; 2] = ["dll", "vst3"];
/// How far right and down each processor made from one drop goes from the one before
/// (0x140079a10 adds 100 to both after each plugin).
const STEP: f32 = 100.0;

/// The original compares the name's ending case by case (0x140121a30); here "DELAY.DLL" counts too.
fn has_type(p: &Path, types: &[&str]) -> bool {
    p.extension().is_some_and(|e| types.iter().any(|t| e.eq_ignore_ascii_case(t)))
}

pub fn is_plugin(p: &Path) -> bool {
    has_type(p, &PLUGIN_TYPES)
}

pub fn is_sound(p: &Path) -> bool {
    has_type(p, &SOUND_TYPES)
}

/// Whether the board takes a drop: it does when any plugin or sound file is among the files.
pub fn wanted(files: &[PathBuf]) -> bool {
    files.iter().any(|f| is_plugin(f) || is_sound(f))
}

/// Patch files: the main panel takes names ending in ".pdl" (0x140282c30), compared case by case
/// (0x140121a30); here "SONGS.PDL" counts too.
fn is_patch(p: &Path) -> bool {
    has_type(p, &["pdl"])
}

/// A drop's patch files: the one that ends up open and those that can't be found. The original
/// loads each ".pdl" that is a file in turn (existsAsFile, then loadDocument), so the last one is
/// what stays; any other name, a folder included, gets its own "Could not locate file: " message.
fn patch_files(files: &[PathBuf]) -> (Option<PathBuf>, Vec<PathBuf>) {
    let (found, missing): (Vec<PathBuf>, Vec<PathBuf>) = files.iter().filter(|f| is_patch(f)).cloned().partition(|f| f.is_file());
    (found.into_iter().last(), missing)
}

/// The same file however its path is written.
fn file_key(p: &str) -> String {
    p.replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

/// The plugin files a drop brings: those dropped, and those in dropped folders, but only when a
/// plugin file itself is among the files (scanAndAddDragAndDroppedFiles 0x1401001e0 goes into
/// folders, and filesDropped only calls it then).
fn plugin_files(files: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !files.iter().any(|f| is_plugin(f)) {
        return out;
    }
    for f in files {
        if is_plugin(f) {
            out.push(f.clone());
        } else if f.is_dir() {
            let dir = [f.display().to_string()];
            out.extend(plugins::candidates(&dir, &dir));
        }
    }
    let mut seen = HashSet::new();
    out.retain(|f| seen.insert(file_key(&f.to_string_lossy())));
    out
}

/// A drop whose new plugin files are still being examined.
pub struct PendingDrop {
    at: Pos2,
    /// The plugin files in drop order, each with its plugins once known.
    plugins: Vec<(PathBuf, Option<Result<Vec<PluginInfo>, String>>)>,
    sounds: Vec<PathBuf>,
    scan: Option<Scan>,
    /// The entries of `plugins` the scan examines, in its order, and the one it is on.
    scanned: Vec<usize>,
    current: Option<usize>,
}

impl PendingDrop {
    /// Takes in what the scan has found so far; true once nothing is left to wait for.
    fn ready(&mut self) -> bool {
        let Some(scan) = &self.scan else { return true };
        loop {
            match scan.rx.try_recv() {
                Ok(ScanMsg::Scanning(_, i, _)) => self.current = self.scanned.get(i).copied(),
                Ok(ScanMsg::Found(list)) => {
                    if let Some(k) = self.current {
                        self.plugins[k].1 = Some(Ok(list));
                    }
                }
                Ok(ScanMsg::Failed(_, e)) => {
                    if let Some(k) = self.current {
                        self.plugins[k].1 = Some(Err(e));
                    }
                }
                Ok(ScanMsg::Done) | Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => return false,
            }
        }
        self.scan = None;
        true
    }
}

impl App {
    /// Files let go over the board at `at` (field position).
    pub(super) fn files_dropped(&mut self, files: Vec<PathBuf>, at: Pos2) {
        let sounds = files.iter().filter(|f| is_sound(f)).cloned().collect();
        let mut d = PendingDrop { at, plugins: Vec::new(), sounds, scan: None, scanned: Vec::new(), current: None };
        // Plugins already in the list are used as they are (scanAndAddFile with dontRescan set);
        // the rest are examined first, away from the window, as a scan from the plugin list is.
        let mut new_files = Vec::new();
        for f in plugin_files(&files) {
            let key = file_key(&f.to_string_lossy());
            let known: Vec<PluginInfo> = self.settings.plugins.iter().filter(|p| file_key(&p.file) == key).cloned().collect();
            if known.is_empty() {
                d.scanned.push(d.plugins.len());
                new_files.push(f.clone());
                d.plugins.push((f, None));
            } else {
                d.plugins.push((f, Some(Ok(known))));
            }
        }
        if !new_files.is_empty() {
            let ctx = self.egui_ctx.clone();
            d.scan = Some(plugins::start_scan(new_files, move || ctx.request_repaint()));
        }
        self.drops.push(d);
        self.poll_drops();
    }

    /// Places each drop once all of its plugin files are known.
    pub(super) fn poll_drops(&mut self) {
        let mut i = 0;
        while i < self.drops.len() {
            if self.drops[i].ready() {
                let d = self.drops.remove(i);
                self.place_drop(d);
            } else {
                i += 1;
            }
        }
    }

    fn place_drop(&mut self, d: PendingDrop) {
        let (mut infos, mut new, mut problems) = (Vec::new(), Vec::new(), Vec::new());
        for (k, (file, res)) in d.plugins.into_iter().enumerate() {
            let name = file.file_name().map_or_else(|| file.display().to_string(), |n| n.to_string_lossy().into_owned());
            match res {
                Some(Ok(list)) if list.is_empty() => problems.push(format!("{name}: no plugin was found in it.")),
                Some(Ok(list)) => {
                    if d.scanned.contains(&k) {
                        new.extend(list.iter().cloned());
                    }
                    infos.extend(list);
                }
                Some(Err(e)) => problems.push(format!("{name}: {e}")),
                None => problems.push(format!("{name}: it couldn't be examined.")),
            }
        }
        // Found plugins join the list (addType), as a scan from the plugin list adds them.
        if !new.is_empty() {
            self.remember_plugins(new);
        }
        let ctx = self.ctx();
        let mut pos = d.at;
        let mut added = false;
        for info in infos {
            match self.graph.add_plugin(&info, pos, &ctx) {
                Ok(_) => added = true,
                Err(e) => self.message("Couldn't create filter", &format!("Could not load {}:\n{e}", info.name)),
            }
            pos += vec2(STEP, STEP);
        }
        // The original puts a File Player for every dropped file on the same spot, and only when
        // no plugin file came with them; here each sound file gets one, a step apart, after the
        // plugins.
        for f in d.sounds {
            let id = self.graph.add_builtin(Kind::FilePlayer, pos, &ctx);
            if let Some(NodeKind::Builtin(b)) = self.graph.node_mut(id).map(|n| &mut n.kind) {
                b.open_file(&f);
            }
            added = true;
            pos += vec2(STEP, STEP);
        }
        if !problems.is_empty() {
            self.message("Plugin Scan", &format!("Some dropped files gave no plugin:\n{}", problems.join("\n")));
        }
        if added {
            self.field.hide_hint();
            self.rebuild();
            self.dirty = true;
        }
    }

    /// Files let go below the menu bar that the board didn't take: over the bottom bar or a
    /// scrollbar, or over the board with nothing it wants. JUCE hands a drop to the innermost
    /// interested component, so the board has first say where it lies; the menu bar belongs to
    /// the window rather than the main panel, so drops there are ignored.
    pub(super) fn panel_drop(&mut self, ui: &Ui, panel: Rect) {
        let files: Vec<PathBuf> = ui.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        // While the unsaved-changes question is up, a drop mustn't take the place of its command.
        if !files.iter().any(|f| is_patch(f)) || crate::subwin::modal() || self.dlg.confirm.is_some() {
            return;
        }
        // A dialog or menu over the panel isn't the panel. The window system reports no drop
        // point, so with the pointer unknown the drop counts as the panel's.
        let ctx = ui.ctx();
        let over_panel = crate::field::pointer_now(ctx).is_none_or(|at| {
            panel.contains(at) && ctx.layer_id_at(at).is_none_or(|l| matches!(l.order, Order::Background | Order::Tooltip))
        });
        if over_panel {
            self.patches_dropped(&files);
        }
    }

    /// Opens the patch file that ends up open in the original, as File > Open does: asking about
    /// unsaved changes first, and becoming the file that Save writes. The original swaps the
    /// patches in without either, so its next Save overwrote the file that was open before.
    fn patches_dropped(&mut self, files: &[PathBuf]) {
        let (open, missing) = patch_files(files);
        for f in missing {
            self.message("File error", &format!("Could not locate file: {}", f.display()));
        }
        if let Some(p) = open {
            self.dropped_patch = Some(p);
            self.run(Cmd::OpenDropped);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_board_takes_plugin_and_sound_files() {
        let p = |s: &str| PathBuf::from(s);
        assert!(wanted(&[p(r"C:\fx\Delay.dll")]));
        assert!(wanted(&[p(r"C:\fx\Reverb.vst3")]));
        assert!(wanted(&[p("notes.txt"), p(r"D:\takes\Riff.FLAC")]));
        assert!(!wanted(&[p("notes.txt"), p(r"C:\fx")]));
        assert!(!wanted(&[]));
        assert!(is_sound(&p("a.aiff")) && is_sound(&p("a.WMA")) && is_sound(&p("a.mp3")) && !is_sound(&p("a.dll")));
        assert!(!is_plugin(&p("Delay.dll.txt")));
    }

    #[test]
    fn folders_are_searched_only_when_a_plugin_file_comes_with_them() {
        let dir = std::env::temp_dir().join(format!("pedalhost-test-{}-drop", std::process::id()));
        std::fs::create_dir_all(dir.join("more")).unwrap();
        for f in ["A.dll", "more\\B.DLL", "song.wav"] {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        let a = dir.join("A.dll");
        let only_folder = plugin_files(&[dir.clone(), dir.join("song.wav")]);
        let with_plugin = plugin_files(&[a.clone(), dir.clone()]);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(only_folder.is_empty());
        // The dropped plugin file comes first and isn't repeated when its folder is searched too.
        assert_eq!(with_plugin, vec![a, dir.join("more").join("B.DLL")]);
    }

    #[test]
    fn the_last_patch_file_found_opens_and_the_rest_are_reported() {
        let dir = std::env::temp_dir().join(format!("pedalhost-test-{}-patches", std::process::id()));
        std::fs::create_dir_all(dir.join("folder.pdl")).unwrap();
        for f in ["first.pdl", "SET.PDL", "song.wav"] {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        let files = ["gone.pdl", "first.pdl", "song.wav", "folder.pdl", "SET.PDL", "notes.txt"].map(|f| dir.join(f));
        let (open, missing) = patch_files(&files);
        let none = patch_files(&[dir.join("song.wav")]);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(open, Some(dir.join("SET.PDL")));
        assert_eq!(missing, vec![dir.join("gone.pdl"), dir.join("folder.pdl")]);
        assert_eq!(none, (None, Vec::new()));
    }
}
