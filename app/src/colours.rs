//! Named colours of the original "Colour Schemes" dialog (defaults from 0x140026970).

use crate::pdl::El;
use egui::Color32;

pub const NAMES: [(&str, u32); 22] = [
    ("Window Background", 0xFFEEECE1),
    ("Field Background", 0xFFF3F2EB),
    ("Text Colour", 0xFF000000),
    ("Plugin Border", 0xFFB0B0FF),
    ("Plugin Background", 0xFFFFFFFF),
    ("Button Colour", 0xFFEEECE1),
    ("Button Highlight", 0xB0B0B0FF),
    ("Text Editor Colour", 0xFFFFFFFF),
    ("Dialog Inner Background", 0xFFFFFFFF),
    ("CPU Meter Colour", 0xB0B0B0FF),
    ("Slider Colour", 0xFF9A9181),
    ("List Selected Colour", 0xFFB0B0FF),
    ("VU Meter Lower Colour", 0x7F00BF00),
    ("VU Meter Upper Colour", 0x7FFFFF00),
    ("VU Meter Over Colour", 0x7FFF0000),
    ("Vector Colour", 0x80000000),
    ("Menu Selection Colour", 0x40000000),
    ("Waveform Colour", 0xFFB0B0FF),
    ("Level Dial Colour", 0xFF8C8CCC),
    ("Tick Box Colour", 0x809A9181),
    ("Audio Connection", 0xFF8C8CCC),
    ("Parameter Connection", 0xFFCCA88F),
];

pub const WINDOW_BG: usize = 0;
pub const FIELD_BG: usize = 1;
pub const TEXT: usize = 2;
pub const PLUGIN_BORDER: usize = 3;
pub const PLUGIN_BG: usize = 4;
pub const BUTTON: usize = 5;
pub const BUTTON_HIGHLIGHT: usize = 6;
pub const TEXT_EDITOR: usize = 7;
pub const DIALOG_INNER: usize = 8;
pub const CPU_METER: usize = 9;
pub const SLIDER: usize = 10;
pub const LIST_SELECTED: usize = 11;
pub const VU_LOWER: usize = 12;
pub const VU_UPPER: usize = 13;
pub const VU_OVER: usize = 14;
pub const VECTOR: usize = 15;
pub const MENU_SELECTION: usize = 16;
pub const WAVEFORM: usize = 17;
pub const LEVEL_DIAL: usize = 18;
pub const TICK_BOX: usize = 19;
pub const AUDIO_CONNECTION: usize = 20;
pub const PARAM_CONNECTION: usize = 21;

pub fn argb(v: u32) -> Color32 {
    let [a, r, g, b] = v.to_be_bytes();
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

pub fn to_argb(c: Color32) -> u32 {
    let [r, g, b, a] = c.to_srgba_unmultiplied();
    u32::from_be_bytes([a, r, g, b])
}

/// JUCE's `PixelARGB::premultiply`: see-through colours are premultiplied in sRGB values and
/// blended that way. egui's own conversion premultiplies in linear light, which draws the
/// half-transparent defaults (Tick Box, Button Highlight, the meters) much paler than the
/// original does.
fn premultiply(r: u8, g: u8, b: u8, a: u8) -> Color32 {
    if a == 255 {
        return Color32::from_rgb(r, g, b);
    }
    let f = |v: u8| ((v as u32 * a as u32 + 0x7f) >> 8) as u8;
    Color32::from_rgba_premultiplied(f(r), f(g), f(b), a)
}

/// The straight sRGB channels of a colour premultiplied as `premultiply` does.
fn unpremultiply(c: Color32) -> [u8; 4] {
    let a = c.a() as u32;
    if a == 0 || a == 255 {
        return [c.r(), c.g(), c.b(), c.a()];
    }
    let f = |v: u8| ((v as u32 * 255 + a / 2) / a).min(255) as u8;
    [f(c.r()), f(c.g()), f(c.b()), c.a()]
}

/// JUCE `Colour::brighter`: each channel moves towards 255 by 1/(1+amount), truncating.
pub fn brighter(c: Color32, amount: f32) -> Color32 {
    let [r, g, b, a] = unpremultiply(c);
    let f = |v: u8| (255.0 - (255.0 - v as f32) / (1.0 + amount)) as u8;
    premultiply(f(r), f(g), f(b), a)
}

pub fn darker(c: Color32, amount: f32) -> Color32 {
    let [r, g, b, a] = unpremultiply(c);
    let f = |v: u8| (v as f32 / (1.0 + amount)) as u8;
    premultiply(f(r), f(g), f(b), a)
}

/// A straight (unpremultiplied) colour ready to draw, premultiplied as JUCE does.
pub fn draw(c: [u8; 4]) -> Color32 {
    premultiply(c[0], c[1], c[2], c[3])
}

/// JUCE `Colour::withAlpha (float)`.
pub fn with_alpha(c: [u8; 4], a: f32) -> [u8; 4] {
    [c[0], c[1], c[2], (a.clamp(0.0, 1.0) * 255.0).round() as u8]
}

/// JUCE `Colour::withMultipliedAlpha`.
pub fn mult_alpha(c: [u8; 4], m: f32) -> [u8; 4] {
    [c[0], c[1], c[2], (c[3] as f32 * m).round().clamp(0.0, 255.0) as u8]
}

/// JUCE `Colour::overlaidWith`: `src` laid over `dst`, both straight colours.
pub fn overlaid(dst: [u8; 4], src: [u8; 4]) -> [u8; 4] {
    let da = dst[3] as i32;
    if da == 0 {
        return src;
    }
    let inv = 255 - src[3] as i32;
    let ra = 255 - (((255 - da) * inv) >> 8);
    if ra <= 0 {
        return dst;
    }
    let k = inv * da / ra;
    let ch = |d: u8, s: u8| (s as i32 + (((d as i32 - s as i32) * k) >> 8)).clamp(0, 255) as u8;
    [ch(dst[0], src[0]), ch(dst[1], src[1]), ch(dst[2], src[2]), ra as u8]
}

/// JUCE `Colour::withMultipliedBrightness`: the HSB brightness scaled (at most 1), hue and
/// saturation kept, which scales every channel alike.
pub fn mult_brightness(c: [u8; 4], m: f32) -> [u8; 4] {
    let v = c[0].max(c[1]).max(c[2]) as f32;
    if v <= 0.0 {
        return c;
    }
    let k = (v * m.max(0.0)).min(255.0) / v;
    let f = |x: u8| (x as f32 * k).round().clamp(0.0, 255.0) as u8;
    [f(c[0]), f(c[1]), f(c[2]), c[3]]
}

/// Premultiplied `src` drawn over premultiplied `dst`.
pub fn over(src: Color32, dst: Color32) -> Color32 {
    let k = 255 - src.a() as u32;
    let f = |s: u8, d: u8| (s as u32 + (d as u32 * k + 127) / 255).min(255) as u8;
    Color32::from_rgba_premultiplied(f(src.r(), dst.r()), f(src.g(), dst.g()), f(src.b(), dst.b()), f(src.a(), dst.a()))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Scheme {
    pub name: String,
    pub colours: Vec<Color32>,
}

impl Default for Scheme {
    fn default() -> Self {
        Scheme { name: "default".into(), colours: NAMES.iter().map(|(_, v)| argb(*v)).collect() }
    }
}

impl Scheme {
    /// A colour ready to draw: stored as the colour dialog edits it, premultiplied as JUCE does.
    pub fn get(&self, idx: usize) -> Color32 {
        let c = self.stored(idx);
        if matches!(c.a(), 0 | 255) {
            return c;
        }
        let [r, g, b, a] = c.to_srgba_unmultiplied();
        premultiply(r, g, b, a)
    }

    fn stored(&self, idx: usize) -> Color32 {
        self.colours.get(idx).copied().unwrap_or(Color32::BLACK)
    }

    /// The colour's straight sRGB channels, as JUCE's `Colour` holds them before drawing.
    pub fn straight(&self, idx: usize) -> [u8; 4] {
        self.stored(idx).to_srgba_unmultiplied()
    }

    pub fn to_xml(&self) -> String {
        let mut root = El::new("Pedalboard2ColourScheme");
        for (i, (name, _)) in NAMES.iter().enumerate() {
            root.children.push(El::new("Colour").attr("name", name).attr("value", format!("{:08x}", to_argb(self.stored(i)))));
        }
        root.to_document()
    }

    pub fn from_xml(text: &str, name: &str) -> Option<Scheme> {
        let root = El::parse(text).ok()?;
        if root.name != "Pedalboard2ColourScheme" {
            return None;
        }
        let mut s = Scheme { name: name.to_string(), ..Default::default() };
        for c in root.children.iter().filter(|c| c.name.eq_ignore_ascii_case("colour")) {
            let (Some(n), Some(v)) = (c.get("name"), c.get("value")) else { continue };
            if let (Some(i), Ok(val)) = (NAMES.iter().position(|(k, _)| *k == n), u32::from_str_radix(v.trim(), 16)) {
                s.colours[i] = argb(val);
            }
        }
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn see_through_colours_draw_like_juce_and_save_unchanged() {
        let s = Scheme::default();
        // Tick Box 0x809A9181 is half of each channel, so over white it draws as 0xCCC8C0.
        let t = s.get(TICK_BOX);
        assert_eq!([t.r(), t.g(), t.b(), t.a()], [77, 72, 64, 128]);
        assert_eq!(s.get(WINDOW_BG), Color32::from_rgb(0xEE, 0xEC, 0xE1));
        assert!(s.to_xml().contains("809a9181"));
        assert_eq!(s.straight(TICK_BOX), [0x9A, 0x91, 0x81, 0x80]);
        // Additive (alpha 0) stored colours pass through get unchanged, and missing slots are black.
        let mut s = Scheme::default();
        s.colours[TEXT] = Color32::from_rgb_additive(10, 20, 30);
        assert_eq!(s.get(TEXT).to_array(), [10, 20, 30, 0]);
        assert_eq!(s.get(999), Color32::BLACK);
        assert_eq!(s.straight(999), [0, 0, 0, 255]);
    }

    #[test]
    fn overlaid_colours_match_juce_glass_sphere_shades() {
        // drawGlassSphere: white overlaid with the Tick Box colour at 0.3 alpha, then at full.
        let tick = Scheme::default().straight(TICK_BOX);
        assert_eq!(overlaid([255; 4], mult_alpha(tick, 0.3)), [239, 238, 235, 255]);
        assert_eq!(overlaid([255; 4], tick), [204, 199, 191, 255]);
        assert_eq!(overlaid([0, 0, 0, 0], tick), tick, "nothing underneath gives the top colour");
        // Translucent and opaque destinations exercise JUCE's alpha rounding and channel scaling.
        assert_eq!(overlaid([200, 150, 100, 128], [100, 50, 25, 128]), [132, 82, 49, 192]);
        assert_eq!(overlaid([10, 20, 30, 255], [200, 100, 50, 64]), [58, 40, 35, 255]);
    }

    #[test]
    fn premultiplied_over_blends_channels_and_alpha() {
        let src = Color32::from_rgba_premultiplied(10, 100, 200, 128);
        let dst = Color32::from_rgba_premultiplied(200, 50, 25, 200);
        assert_eq!(over(src, dst).to_array(), [110, 125, 212, 228]);
        assert_eq!(over(Color32::from_rgb(10, 20, 30), Color32::from_rgb(200, 100, 50)).to_array(), [10, 20, 30, 255]);
    }

    #[test]
    fn colour_schemes_round_trip_and_tolerate_bad_files() {
        let mut s = Scheme::default();
        s.colours[WINDOW_BG] = argb(0xFF112233);
        let xml = s.to_xml();
        assert!(xml.starts_with("<?xml"));
        assert!(xml.contains("<Colour name=\"Window Background\" value=\"ff112233\"/>"));
        let back = Scheme::from_xml(&xml, "custom").unwrap();
        assert_eq!(back.name, "custom");
        assert_eq!(to_argb(back.colours[WINDOW_BG]), 0xFF112233);
        assert_eq!(back.straight(WINDOW_BG), [0x11, 0x22, 0x33, 0xFF]);
        // Only known names and valid hex are accepted; missing colours keep the defaults.
        let partial = r#"<Pedalboard2ColourScheme>
            <colour name="Text Colour" value=" ff102030 "/>
            <Colour name="Nope" value="ff000000"/>
            <Colour name="Plugin Border" value="zzz"/>
            <Colour name="Field Background"/>
            <Colour value="ff445566"/>
        </Pedalboard2ColourScheme>"#;
        let p = Scheme::from_xml(partial, "p").unwrap();
        assert_eq!(to_argb(p.colours[TEXT]), 0xFF102030);
        assert_eq!(p.colours[PLUGIN_BORDER], Scheme::default().colours[PLUGIN_BORDER]);
        assert_eq!(p.colours[FIELD_BG], Scheme::default().colours[FIELD_BG]);
        assert_eq!(p.name, "p");
        assert!(Scheme::from_xml("<Other/>", "x").is_none());
        assert!(Scheme::from_xml("not xml", "x").is_none());
    }

    #[test]
    fn brighter_and_darker_unpremultiply_translucent_colours() {
        // Raw premultiplied colours with an odd and even alpha exercise JUCE's rounding.
        let low = Color32::from_rgba_premultiplied(1, 64, 127, 128);
        assert_eq!(brighter(low, 1.0).to_array(), [64, 95, 127, 128]);
        assert_eq!(darker(low, 1.0).to_array(), [0, 32, 63, 128]);
        let odd = Color32::from_rgba_premultiplied(3, 64, 127, 129);
        assert_eq!(brighter(odd, 0.5).to_array(), [45, 85, 127, 129]);
        assert_eq!(darker(odd, 0.5).to_array(), [2, 42, 84, 129]);
        // Fully transparent colours keep the zero-alpha premultiplied result.
        let clear = Color32::from_rgba_premultiplied(10, 20, 30, 0);
        assert_eq!(brighter(clear, 1.0).to_array(), [0, 0, 0, 0]);
        assert_eq!(darker(clear, 1.0).to_array(), [0, 0, 0, 0]);
    }

    #[test]
    fn colour_maths_helpers_follow_juce_truncation_and_clamping() {
        assert_eq!(with_alpha([1, 2, 3, 4], 0.5), [1, 2, 3, 128]);
        assert_eq!(with_alpha([1, 2, 3, 4], 2.0), [1, 2, 3, 255]);
        assert_eq!(with_alpha([1, 2, 3, 4], -1.0), [1, 2, 3, 0]);
        assert_eq!(mult_alpha([1, 2, 3, 200], 0.5), [1, 2, 3, 100]);
        assert_eq!(mult_alpha([1, 2, 3, 200], 2.0), [1, 2, 3, 255]);
        assert_eq!(mult_brightness([0, 0, 0, 7], 0.5), [0, 0, 0, 7]);
        assert_eq!(mult_brightness([100, 50, 25, 9], 0.5), [50, 25, 13, 9]);
        assert_eq!(mult_brightness([100, 50, 25, 9], 4.0), [255, 128, 64, 9]);
        assert_eq!(mult_brightness([100, 50, 25, 9], -1.0), [0, 0, 0, 9]);
        assert_eq!(darker(Color32::from_rgb(200, 100, 50), 1.0).to_srgba_unmultiplied(), [100, 50, 25, 255]);
        assert_eq!(brighter(Color32::from_rgb(100, 0, 200), 1.0).to_srgba_unmultiplied(), [177, 127, 227, 255]);
        assert_eq!(draw([255, 128, 0, 128]).to_array(), [127, 64, 0, 128]);
        assert_eq!(draw([10, 20, 30, 0]).to_array(), [0, 0, 0, 0]);
        assert_eq!(draw([10, 20, 30, 255]).to_array(), [10, 20, 30, 255]);
    }
}
