//! Where the window was last left. Also the mode, the size, the volume, and the equalizer.
//! A file that only has `x` and `y` still loads.

use std::path::{Path, PathBuf};
use crate::{visualizer::{style, EFFECTS}, Appearance, VisualStyle, VisualizationMode};
use slint::winit_030::winit::{self, dpi::{PhysicalPosition, PhysicalSize}};

pub(super) fn work_area(monitor: &winit::monitor::MonitorHandle) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
        use winit::platform::windows::MonitorHandleExtWindows;
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        // SAFETY: winit owns this monitor handle and info is a sized, writable MONITORINFO.
        if unsafe { GetMonitorInfoW(monitor.hmonitor() as _, &mut info) } != 0 {
            let r = info.rcWork;
            return (PhysicalPosition::new(r.left, r.top),
                PhysicalSize::new((r.right - r.left) as u32, (r.bottom - r.top) as u32));
        }
    }
    (monitor.position(), monitor.size())
}

impl Copy for VisualStyle {}
impl Copy for Appearance {}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub x: f32,
    pub y: f32,
    pub mode: Option<i32>,
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub large_queue_width: Option<f32>,
    pub volume: Option<f32>,
    pub eq_on: Option<bool>,
    pub eq_open: Option<bool>,
    pub visualizer_mode: VisualizationMode,
    pub appearance: Appearance,
    pub preamp: Option<f32>,
    pub bands: Option<[f32; 10]>,
    pub ultra_position: Option<(f32, f32)>,
    pub mini_position: Option<(f32, f32)>,
    pub normal_position: Option<(f32, f32)>,
}

/// Compare persisted settings, ignoring subpixel window-manager rounding.
pub fn same(left: Place, right: Place) -> bool {
    fn near(left: Option<f32>, right: Option<f32>, tolerance: f32) -> bool {
        match (left, right) {
            (Some(left), Some(right)) => (left - right).abs() < tolerance,
            (None, None) => true,
            _ => false,
        }
    }
    fn same_position(left: Option<(f32, f32)>, right: Option<(f32, f32)>) -> bool {
        match (left, right) {
            (Some((lx, ly)), Some((rx, ry))) => (lx - rx).abs() < 0.5 && (ly - ry).abs() < 0.5,
            (None, None) => true,
            _ => false,
        }
    }
    (left.x - right.x).abs() < 0.5
        && (left.y - right.y).abs() < 0.5
        && left.mode == right.mode
        && same_position(left.ultra_position, right.ultra_position)
        && same_position(left.mini_position, right.mini_position)
        && same_position(left.normal_position, right.normal_position)
        && near(left.width, right.width, 0.5)
        && near(left.height, right.height, 0.5)
        && near(left.large_queue_width, right.large_queue_width, 0.5)
        && near(left.volume, right.volume, 0.005)
        && left.eq_on == right.eq_on
        && left.eq_open == right.eq_open
        && left.visualizer_mode == right.visualizer_mode
        && left.appearance == right.appearance
        && near(left.preamp, right.preamp, 0.05)
        && match (left.bands, right.bands) {
            (Some(left), Some(right)) => left.iter().zip(right).all(|(a, b)| (a - b).abs() < 0.05),
            (None, None) => true,
            _ => false,
        }
}

pub fn path() -> PathBuf {
    crate::paths::dir().join("window-place.toml")
}

pub fn load() -> Option<Place> {
    let text = std::fs::read_to_string(path()).ok()?;
    parse(&text)
}

pub fn save(place: Place) {
    let _ = save_at(&path(), place);
}

fn save_at(path: &Path, place: Place) -> std::io::Result<bool> {
    // The timer filters unchanged snapshots in memory. Also deduplicate explicit
    // saves (notably shutdown) against the file, without touching its timestamp.
    if std::fs::read_to_string(path).ok().and_then(|text| parse(&text))
        .is_some_and(|saved| same(saved, place))
    {
        return Ok(false);
    }
    let mut body = format!("x = {}\ny = {}\n", place.x, place.y);
    if let Some((x, y)) = place.ultra_position {
        body.push_str(&format!("ultra-x = {x}\nultra-y = {y}\n"));
    }
    if let Some((x, y)) = place.mini_position {
        body.push_str(&format!("mini-x = {x}\nmini-y = {y}\n"));
    }
    if let Some((x, y)) = place.normal_position {
        body.push_str(&format!("normal-x = {x}\nnormal-y = {y}\n"));
    }
    if let Some(mode) = place.mode {
        body.push_str(&format!("mode = {mode}\n"));
    }
    if let Some(width) = place.width {
        body.push_str(&format!("width = {width}\n"));
    }
    if let Some(height) = place.height {
        body.push_str(&format!("height = {height}\n"));
    }
    if let Some(width) = place.large_queue_width {
        body.push_str(&format!("large-queue-width = {width}\n"));
    }
    if let Some(volume) = place.volume {
        body.push_str(&format!("volume = {volume}\n"));
    }
    if let Some(eq_on) = place.eq_on {
        body.push_str(&format!("eq = {}\n", if eq_on { "true" } else { "false" }));
    }
    if let Some(eq_open) = place.eq_open {
        body.push_str(&format!(
            "eq-open = {}\n",
            if eq_open { "true" } else { "false" }
        ));
    }
    let mut look = place.appearance;
    if look.auto_hide {
        body.push_str("ultra-auto-hide = true\n");
    }
    if look != Appearance::default() {
        body.push_str(&format!(
            "theme = {}\nadaptive-theme = {}\naccent = \"{:02x}{:02x}{:02x}\"\n\
             opacity = {}\nblur = {}\nwave-width = {}\nwave-gap = {}\nround-bars = {}\n\
             animation-speed = {}\nnotice-corner = {}\ndensity = {}\n",
            look.preset, look.adaptive, look.accent.red(), look.accent.green(), look.accent.blue(),
            look.opacity, look.blur, look.wave_width, look.wave_gap, look.round_bars,
            look.speed, look.notice_corner, look.density,
        ));
        body.push_str(&format!(
            "lyrics-size = {}\nlyrics-color = {}\nlyrics-opacity = {}\n",
            look.lyrics_size, look.lyrics_color, look.lyrics_opacity,
        ));
        body.push_str(&format!(
            "visual-speed = {}\nvisual-economy = {}\nshared-visuals = {}\n",
            look.visual_speed, look.visual_economy, look.shared_visuals,
        ));
        let mut save_style = |key: &str, effect: VisualStyle| {
            if effect != VisualStyle::default() {
                body.push_str(&format!("effect-{key} = \"{},{},{}\"\n", effect.glow, effect.trail_ms, effect.palette));
            }
        };
        save_style("shared", look.shared_effect);
        for (mode, key) in EFFECTS {
            save_style(key, *style(&mut look, mode).unwrap());
        }
    }
    match place.visualizer_mode {
        VisualizationMode::Cover => {}
        VisualizationMode::Stereo => body.push_str("visualizer = \"stereo\"\n"),
        VisualizationMode::Spectrum => body.push_str("visualizer = \"spectrum\"\n"),
        VisualizationMode::Scope => body.push_str("visualizer = \"scope\"\n"),
        VisualizationMode::Waterfall => body.push_str("visualizer = \"waterfall\"\n"),
        VisualizationMode::Vectorscope => body.push_str("visualizer = \"vectorscope\"\n"),
        VisualizationMode::StereoBloom => body.push_str("visualizer = \"stereo-bloom\"\n"),
        VisualizationMode::Chroma => body.push_str("visualizer = \"chroma\"\n"),
        VisualizationMode::Vinyl => body.push_str("visualizer = \"vinyl\"\n"),
        VisualizationMode::AnalogVu => body.push_str("visualizer = \"analog-vu\"\n"),
        VisualizationMode::CircularSpectrum => body.push_str("visualizer = \"circular-spectrum\"\n"),
        mode => {
            let (_, key) = EFFECTS.iter().find(|&&(m, _)| m == mode).unwrap();
            body.push_str(&format!("visualizer = \"{key}\"\n"));
        }
    }
    if let Some(preamp) = place.preamp {
        body.push_str(&format!("preamp = {preamp}\n"));
    }
    if let Some(bands) = place.bands {
        let text = bands
            .iter()
            .map(|gain| format!("{gain:.1}"))
            .collect::<Vec<_>>()
            .join(",");
        body.push_str(&format!("bands = {text}\n"));
    }
    std::fs::write(path, body)?;
    Ok(true)
}

pub fn parse(text: &str) -> Option<Place> {
    let mut x = None;
    let mut y = None;
    let mut mode = None;
    let mut width = None;
    let mut height = None;
    let mut large_queue_width = None;
    let mut volume = None;
    let mut eq_on = None;
    let mut eq_open = None;
    let mut visualizer_mode = VisualizationMode::Cover;
    let mut appearance = Appearance::default();
    let mut preamp = None;
    let mut bands = None;
    let mut ultra_x = None;
    let mut ultra_y = None;
    let mut mini_x = None;
    let mut mini_y = None;
    let mut normal_x = None;
    let mut normal_y = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        match key.trim() {
            "x" => x = parse_f32(value),
            "y" => y = parse_f32(value),
            "ultra-x" => ultra_x = parse_f32(value),
            "ultra-y" => ultra_y = parse_f32(value),
            "ultra-auto-hide" => appearance.auto_hide = parse_bool(value).unwrap_or(false),
            "mini-x" => mini_x = parse_f32(value),
            "mini-y" => mini_y = parse_f32(value),
            "normal-x" => normal_x = parse_f32(value),
            "normal-y" => normal_y = parse_f32(value),
            "mode" => {
                if let Ok(parsed) = value.parse::<i32>() {
                    if (0..=3).contains(&parsed) {
                        mode = Some(parsed);
                    }
                }
            }
            "width" => width = positive(value),
            "height" => height = positive(value),
            "large-queue-width" => large_queue_width = positive(value),
            "volume" => {
                if let Some(parsed) = parse_f32(value) {
                    if (0.0..=1.0).contains(&parsed) {
                        volume = Some(parsed);
                    }
                }
            }
            "eq" => eq_on = parse_bool(value),
            "eq-open" => eq_open = parse_bool(value),
            "adaptive-theme" => appearance.adaptive = parse_bool(value).unwrap_or(true),
            "theme" => read_setting(value, &mut appearance.preset, 0..=3),
            "accent" if value.len() == 6 && value.bytes().all(|b| b.is_ascii_hexdigit()) => {
                if let Ok(rgb) = u32::from_str_radix(value, 16) {
                    appearance.accent = slint::Color::from_argb_encoded(0xff00_0000 | rgb);
                }
            }
            "opacity" => read_setting(value, &mut appearance.opacity, 45..=100),
            "blur" => read_setting(value, &mut appearance.blur, 0..=100),
            "wave-width" => read_setting(value, &mut appearance.wave_width, 1..=6),
            "wave-gap" => read_setting(value, &mut appearance.wave_gap, 0..=4),
            "round-bars" => appearance.round_bars = parse_bool(value).unwrap_or(true),
            "animation-speed" => read_setting(value, &mut appearance.speed, 0..=3),
            "visual-speed" => read_setting(value, &mut appearance.visual_speed, 25..=200),
            "visual-economy" => appearance.visual_economy = parse_bool(value).unwrap_or(false),
            "shared-visuals" => appearance.shared_visuals = parse_bool(value).unwrap_or(false),
            "effect-shared" => appearance.shared_effect = parse_effect(value).unwrap_or_default(),
            "density" => read_setting(value, &mut appearance.density, 0..=2),
            "notice-corner" => read_setting(value, &mut appearance.notice_corner, 0..=4),
            "lyrics-size" => read_setting(value, &mut appearance.lyrics_size, 16..=36),
            "lyrics-color" => read_setting(value, &mut appearance.lyrics_color, 0..=4),
            "lyrics-opacity" => read_setting(value, &mut appearance.lyrics_opacity, 0..=100),
            "visualizer" => visualizer_mode = match value {
                "spectrum" => VisualizationMode::Spectrum,
                "scope" => VisualizationMode::Scope,
                "waterfall" => VisualizationMode::Waterfall,
                "vectorscope" => VisualizationMode::Vectorscope,
                "stereo-bloom" => VisualizationMode::StereoBloom,
                "chroma" => VisualizationMode::Chroma,
                "vinyl" => VisualizationMode::Vinyl,
                "analog-vu" => VisualizationMode::AnalogVu,
                "circular-spectrum" => VisualizationMode::CircularSpectrum,
                "stereo" => VisualizationMode::Stereo,
                // Earlier versions saved the L/R toggle as a boolean.
                _ if parse_bool(value) == Some(true) => VisualizationMode::Stereo,
                key => EFFECTS.iter().find(|&&(_, name)| name == key)
                    .map_or(VisualizationMode::Cover, |&(mode, _)| mode),
            },
            key if key.starts_with("effect-") => {
                if let Some(&(mode, _)) = EFFECTS.iter().find(|&&(_, name)| name == &key[7..]) {
                    if let Some(effect) = parse_effect(value) {
                        *style(&mut appearance, mode).unwrap() = effect;
                    }
                }
            }
            "preamp" => preamp = parse_f32(value).map(crate::eq::clamp_db),
            "bands" => bands = parse_bands(value),
            _ => {}
        }
    }
    Some(Place {
        x: x?,
        y: y?,
        mode,
        width,
        height,
        large_queue_width,
        volume,
        eq_on,
        eq_open,
        visualizer_mode,
        appearance,
        preamp,
        bands,
        ultra_position: ultra_x.zip(ultra_y),
        mini_position: mini_x.zip(mini_y),
        normal_position: normal_x.zip(normal_y),
    })
}

/// A saved size the window can actually open with. Anything else falls back to the mode preset.
pub fn usable_size(width: Option<f32>, height: Option<f32>) -> Option<(f32, f32)> {
    let width = width?;
    let height = height?;
    if width.is_finite()
        && height.is_finite()
        && (200.0..=4000.0).contains(&width)
        && (80.0..=4000.0).contains(&height)
    {
        Some((width, height))
    } else {
        None
    }
}

fn read_setting(value: &str, target: &mut i32, range: std::ops::RangeInclusive<i32>) {
    if let Some(n) = value.parse::<i32>().ok().filter(|n| range.contains(n)) {
        *target = n;
    }
}

fn parse_effect(value: &str) -> Option<VisualStyle> {
    let mut parts = value.split(',');
    let mut take = |range: std::ops::RangeInclusive<i32>| {
        parts.next()?.trim().parse().ok().filter(|n| range.contains(n))
    };
    let effect = VisualStyle { glow: take(0..=100)?, trail_ms: take(0..=1500)?, palette: take(0..=5)? };
    parts.next().is_none().then_some(effect)
}

fn parse_f32(value: &str) -> Option<f32> {
    let parsed = value.parse::<f32>().ok()?;
    parsed.is_finite().then_some(parsed)
}

fn positive(value: &str) -> Option<f32> {
    let parsed = parse_f32(value)?;
    (parsed > 0.0).then_some(parsed)
}

fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_bands(value: &str) -> Option<[f32; 10]> {
    let mut bands = [0.0; 10];
    let mut count = 0;
    for part in value.split(',') {
        if count >= bands.len() {
            return None;
        }
        bands[count] = crate::eq::clamp_db(parse_f32(part.trim())?);
        count += 1;
    }
    (count == bands.len()).then_some(bands)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bare(x: f32, y: f32) -> Place {
        Place {
            x,
            y,
            mode: None,
            width: None,
            height: None,
            large_queue_width: None,
            volume: None,
            eq_on: None,
            eq_open: None,
            visualizer_mode: VisualizationMode::Cover,
            appearance: Appearance::default(),
            preamp: None,
            bands: None,
            ultra_position: None,
            mini_position: None,
            normal_position: None,
        }
    }

    #[test]
    fn restored_visualizer_preserves_the_artwork_and_needle_modes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("window-place.toml");
        let mut place = bare(80.0, 60.0);
        for mode in [VisualizationMode::Vinyl, VisualizationMode::AnalogVu, VisualizationMode::CircularSpectrum, VisualizationMode::StereoBloom] {
            place.visualizer_mode = mode;
            save_at(&path, place).unwrap();
            assert_eq!(parse(&std::fs::read_to_string(&path).unwrap()), Some(place));
        }
    }

    #[test]
    fn visual_effects_keep_independent_palettes_and_zero_trail_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("window-place.toml");
        let mut place = bare(80.0, 60.0);
        for (i, (mode, _)) in EFFECTS.into_iter().enumerate() {
            place.visualizer_mode = mode;
            *style(&mut place.appearance, mode).unwrap() = VisualStyle {
                glow: i as i32 * 12, trail_ms: i as i32 * 180, palette: (i % 6) as i32,
            };
            save_at(&path, place).unwrap();
            assert_eq!(parse(&std::fs::read_to_string(&path).unwrap()), Some(place));
        }
        place.appearance.aurora = VisualStyle::default();
        assert!(save_at(&path, place).unwrap());
        assert_eq!(parse(&std::fs::read_to_string(&path).unwrap()), Some(place));
    }

    #[test]
    fn switching_back_from_a_shared_style_keeps_the_individual_effect_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("window-place.toml");
        let mut place = parse("x=1\ny=2\nvisualizer=neon-thread\neffect-neon-thread=51,0,4\n\
            visual-speed=25\nvisual-economy=true\nshared-visuals=true\neffect-shared=100,1500,2").unwrap();
        assert_eq!(place.visualizer_mode, VisualizationMode::NeonThread);
        assert!(place.appearance.visual_economy && place.appearance.shared_visuals);
        assert_eq!(place.appearance.visual_speed, 25);
        assert_eq!(place.appearance.shared_effect, VisualStyle { glow: 100, trail_ms: 1500, palette: 2 });
        assert_eq!(place.appearance.neon_thread, VisualStyle { glow: 51, trail_ms: 0, palette: 4 });
        for shared in [true, false] {
            place.appearance.shared_visuals = shared;
            assert!(save_at(&path, place).unwrap());
            assert_eq!(parse(&std::fs::read_to_string(&path).unwrap()), Some(place));
        }
    }

    #[test]
    fn bad_effect_values_do_not_corrupt_other_modes() {
        let place = parse("x=1\ny=2\nvisualizer=scope-3d\neffect-aurora=10,0,4\neffect-orbit=101,1,2\n\
            effect-scope-3d=40,-1,0\neffect-plasma=60,1501,0\neffect-galaxy=50,250,6\neffect-liquid-metal=1,2,3,4\n\
            visual-speed=201\nvisual-economy=1\nshared-visuals=yes\neffect-shared=101,0,1").unwrap();
        assert_eq!(place.visualizer_mode, VisualizationMode::ScopeDepth);
        assert_eq!(place.appearance, Appearance {
            aurora: VisualStyle { glow: 10, trail_ms: 0, palette: 4 }, ..Appearance::default()
        });
    }

    #[test]
    fn frequency_spectrum_keeps_legacy_stereo_preference() {
        let old = parse("x=0\ny=0\nvisualizer = true").unwrap();
        assert_eq!(old.visualizer_mode, VisualizationMode::Stereo);
    }

    #[test]
    fn parses_both_coordinates() {
        assert_eq!(parse("x = 120.5\ny = 40\n"), Some(bare(120.5, 40.0)));
    }

    #[test]
    fn rejects_a_file_missing_one_axis() {
        assert_eq!(parse("x = 10\n"), None);
    }

    #[test]
    fn an_old_file_still_parses_without_mode_or_size() {
        let place = parse("x = 12\ny = 8\n").unwrap();
        assert_eq!(place.mode, None);
        assert_eq!(place.width, None);
        assert_eq!(place.large_queue_width, None);
        assert_eq!(place.volume, None);
    }

    #[test]
    fn malformed_appearance_does_not_override_legacy_theme_or_geometry() {
        let place = parse("x=-2\ny=3\nadaptive-theme=false\ntheme=8\nopacity=-1\nblur=101\n\
                           wave-width=0\nwave-gap=-4\naccent=+11abc\nanimation-speed=4\nnotice-corner=5\n\
                           lyrics-size=0\nlyrics-color=5\nlyrics-opacity=101\ndensity=-1").unwrap();
        assert_eq!(place.appearance, Appearance { adaptive: false, ..Appearance::default() });
        assert_eq!((place.x, place.y), (-2.0, 3.0));
    }

    #[test]
    fn transparent_lyrics_and_large_type_survive_restart_without_changing_the_player_theme() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("window-place.toml");
        let mut place = bare(80.0, 60.0);
        place.appearance.lyrics_size = 36;
        place.appearance.lyrics_color = 4;
        place.appearance.lyrics_opacity = 0;
        save_at(&path, place).unwrap();
        assert_eq!(parse(&std::fs::read_to_string(path).unwrap()), Some(place));
    }

    #[test]
    fn parses_mode_size_and_volume() {
        let place =
            parse("x = 3\ny = 4\nmode = 2\nwidth = 1040\nheight = 708\nvolume = 0.35\n").unwrap();
        assert_eq!(place.mode, Some(2));
        assert_eq!(place.width, Some(1040.0));
        assert_eq!(place.height, Some(708.0));
        assert_eq!(place.volume, Some(0.35));
        assert_eq!(
            usable_size(place.width, place.height),
            Some((1040.0, 708.0))
        );
    }

    #[test]
    fn ignores_a_bad_mode_volume_and_tiny_size() {
        let place =
            parse("x = 3\ny = 4\nmode = 9\nvolume = 1.5\nwidth = 10\nheight = 10\n").unwrap();
        assert_eq!(place.mode, None);
        assert_eq!(place.volume, None);
        assert_eq!(place.width, Some(10.0));
        assert_eq!(usable_size(place.width, place.height), None);
    }

    #[test]
    fn invalid_queue_width_does_not_discard_window_settings() {
        for width in ["NaN", "inf", "-1", "0", "bad"] {
            let place = parse(&format!("x=1\ny=2\nmode=2\nlarge-queue-width={width}")).unwrap();
            assert_eq!(place.mode, Some(2));
            assert_eq!(place.large_queue_width, None);
        }
    }

    #[test]
    fn parses_the_equalizer_and_clamps_a_wild_band() {
        let place = parse(
            "x = 1\ny = 2\neq = true\neq-open = false\npreamp = -2.5\nbands = 0,0,0,0,0,6,0,0,0,40\n",
        )
        .unwrap();
        assert_eq!(place.eq_on, Some(true));
        assert_eq!(place.eq_open, Some(false));
        assert_eq!(place.preamp, Some(-2.5));
        let bands = place.bands.unwrap();
        assert_eq!(bands[5], 6.0);
        assert_eq!(bands[9], 12.0);
    }

    #[test]
    fn ultra_restores_its_edge_without_overwriting_other_modes() {
        let place = parse("x=-380\ny=80\nmode=3\nultra-x=-380\nultra-y=80\nultra-auto-hide=true\n\
                           mini-x=70\nmini-y=44\nnormal-x=130\nnormal-y=10").unwrap();
        assert_eq!(place.mode, Some(3));
        assert_eq!(place.ultra_position, Some((-380., 80.)));
        assert_eq!(place.mini_position, Some((70., 44.)));
        assert_eq!(place.normal_position, Some((130., 10.)));
        assert!(place.appearance.auto_hide);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("window-place.toml");
        assert!(save_at(&path, place).unwrap());
        assert!(!save_at(&path, place).unwrap());
        let restored = parse(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(restored, place);
        for invalid in ["ultra-x=7", "ultra-y=5\nultra-x=NaN"] {
            let settings = parse(&format!("x=1\ny=2\n{invalid}")).unwrap();
            assert_eq!(settings.ultra_position, None);
        }
        let mut moved = restored;
        moved.ultra_position = Some((1., 3.));
        assert!(!same(moved, place));
    }

    #[test]
    fn mini_position_is_independent_and_accepts_a_left_hand_monitor() {
        let place = parse("x=80\ny=60\nmode=2\nmini-x=-520\nmini-y=430\n").unwrap();
        assert_eq!((place.x, place.y), (80.0, 60.0));
        assert_eq!(place.mini_position, Some((-520.0, 430.0)));
        let broken = parse("x=80\ny=60\nmini-x=NaN\nmini-y=430\n").unwrap();
        assert_eq!(broken.mini_position, None);
        assert_eq!((broken.x, broken.y), (80.0, 60.0));
    }

    #[test]
    fn normal_position_survives_a_session_closed_in_mini_mode() {
        let place = parse(
            "x=880\ny=920\nmode=0\nmini-x=880\nmini-y=920\nnormal-x=-1200\nnormal-y=60\n",
        )
        .unwrap();
        assert_eq!((place.x, place.y), (880.0, 920.0));
        assert_eq!(place.mini_position, Some((880.0, 920.0)));
        assert_eq!(place.normal_position, Some((-1200.0, 60.0)));
        for coordinates in ["normal-x=80", "normal-x=80\nnormal-y=NaN"] {
            let broken = parse(&format!("x=880\ny=920\n{coordinates}\n")).unwrap();
            assert_eq!(broken.normal_position, None);
            assert_eq!((broken.x, broken.y), (880.0, 920.0));
        }
    }

    #[test]
    fn unchanged_optional_settings_and_subpixel_positions_compare_equal() {
        let place = bare(80.0, 60.0);
        assert!(same(place, place));
        let mut place = place;
        place.mini_position = Some((-520.0, 430.0));
        place.normal_position = Some((80.0, 60.0));
        let mut rounded = place;
        rounded.x += 0.25;
        rounded.normal_position = Some((80.25, 60.25));
        rounded.mini_position = Some((-519.75, 430.25));
        assert!(same(place, rounded));
        rounded.mini_position = Some((-519.0, 430.0));
        assert!(!same(place, rounded));
        rounded = place;
        rounded.normal_position = Some((81.0, 60.0));
        assert!(!same(place, rounded));
    }

    #[test]
    fn explicit_saves_write_only_geometry_mode_or_settings_changes() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SERIAL: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "home-music-window-{}-{}.toml",
            std::process::id(), SERIAL.fetch_add(1, Ordering::Relaxed),
        ));
        let mut place = bare(80.0, 60.0);
        assert!(save_at(&path, place).unwrap());
        assert!(!save_at(&path, place).unwrap());
        for change in 0..31 {
            match change {
                0 => place.x = 100.0,
                1 => place.mode = Some(0),
                2 => place.width = Some(400.0),
                3 => place.height = Some(100.0),
                4 => place.volume = Some(0.4),
                5 => place.eq_on = Some(true),
                6 => place.eq_open = Some(true),
                7 => place.preamp = Some(-2.0),
                8 => place.bands = Some([1.0; 10]),
                9 => place.mini_position = Some((100.0, 60.0)),
                10 => place.normal_position = Some((-1200.0, 80.0)),
                11 => place.large_queue_width = Some(375.5),
                12 => place.visualizer_mode = VisualizationMode::Stereo,
                13 => place.visualizer_mode = VisualizationMode::Spectrum,
                14 => place.visualizer_mode = VisualizationMode::Scope,
                15 => place.visualizer_mode = VisualizationMode::Waterfall,
                16 => place.visualizer_mode = VisualizationMode::Vectorscope,
                17 => place.visualizer_mode = VisualizationMode::Chroma,
                18 => place.appearance.adaptive = false,
                19 => place.appearance.preset = 3,
                20 => place.appearance.accent = slint::Color::from_rgb_u8(1, 25, 240),
                21 => place.appearance.opacity = 100,
                22 => place.appearance.blur = 0,
                23 => place.appearance.wave_width = 1,
                24 => place.appearance.wave_gap = 0,
                25 => place.appearance.round_bars = false,
                26 => place.appearance.speed = 0,
                27 => place.appearance.notice_corner = 4,
                28 => place.appearance.density = 0,
                29 => place.appearance.density = 2,
                _ => place.visualizer_mode = VisualizationMode::Cover,
            }
            assert!(save_at(&path, place).unwrap(), "change {change}");
            assert!(!save_at(&path, place).unwrap(), "unchanged {change}");
            assert_eq!(parse(&std::fs::read_to_string(&path).unwrap()), Some(place));
        }
        std::fs::remove_file(path).unwrap();
    }
}
