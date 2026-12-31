//! Only the playing cover drives the palette, never thumbnails arriving for the library.
use slint::{Color, ComponentHandle, Image};

use crate::{AppWindow, Appearance, ExploreWindow, Theme, ToolsWindow};

pub(super) fn bind(ui: &AppWindow, tools: &ToolsWindow, explore: &ExploreWindow, look: Appearance) {
    crate::visualizer::bind_previews(ui, tools);
    let player = ui.as_weak();
    let browser = explore.as_weak();
    tools.on_change_appearance(move |look| {
        if let (Some(ui), Some(explore)) = (player.upgrade(), browser.upgrade()) {
            let previous = ui.global::<Theme>().get_look();
            ui.global::<Theme>().set_look(look);
            explore.global::<Theme>().set_look(look);
            if previous.preset != look.preset || previous.adaptive != look.adaptive
                || previous.accent != look.accent || previous.blur != look.blur
            {
                ui.invoke_refresh_art();
            }
        }
    });
    // One animation in the player drives all three windows, including hidden dialogs.
    let player = ui.as_weak();
    let settings = tools.as_weak();
    let browser = explore.as_weak();
    ui.on_apply_palette(move |color, tint| {
        let (Some(ui), Some(tools), Some(explore)) = (player.upgrade(), settings.upgrade(), browser.upgrade()) else { return };
        for theme in [ui.global::<Theme>(), tools.global::<Theme>(), explore.global::<Theme>()] {
            theme.set_orange(color);
            theme.set_tint(tint);
        }
    });
    let player = ui.as_weak();
    ui.on_refresh_art(move || {
        let Some(ui) = player.upgrade() else { return };
        let look = ui.global::<Theme>().get_look();
        let pixels = (look.adaptive || ui.get_music_mode()).then(|| ui.get_cover().to_rgba8()).flatten();
        let color = pixels.as_ref().filter(|_| look.adaptive).and_then(|p| accent(p.as_bytes()));
        ui.set_art_tinted(color.is_some());
        ui.set_art_color(readable(color.unwrap_or(look.accent), ui.global::<Theme>().get_light()));
        ui.set_backdrop(pixels.filter(|_| look.blur > 0).and_then(|p| {
            let source = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(p.width(), p.height(), p.as_bytes())?;
            let small = image::imageops::thumbnail(&source, 24, 24);
            let blurred = image::imageops::blur(&small, look.blur as f32 / 20.0);
            Some(Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(blurred.as_raw(), 24, 24)))
        }).unwrap_or_default());
    });
    tools.set_look(look);
    tools.invoke_change_appearance(look);
}

// Keep a user-selected hue visible even at the extremes of the RGB sliders.
fn readable(color: Color, light: bool) -> Color {
    let channels = [color.red(), color.green(), color.blue()].map(f32::from);
    let luma = 0.213 * channels[0] + 0.715 * channels[1] + 0.072 * channels[2];
    let [r, g, b] = if light && luma > 100.0 {
        channels.map(|v| v * 100.0 / luma)
    } else if !light && luma < 140.0 {
        channels.map(|v| v + (255.0 - v) * (140.0 - luma) / (255.0 - luma))
    } else {
        return color;
    };
    Color::from_rgb_u8(r.round() as u8, g.round() as u8, b.round() as u8)
}

// Quantize into a small histogram so opposing hues don't average to gray. Weight
// by chroma, ignore transparent padding and keep a readable accent on dark panels.
fn accent(rgba: &[u8]) -> Option<Color> {
    let mut bins = [[0u32; 4]; 512];
    for pixel in rgba.chunks_exact(4) {
        let [r, g, b, a] = [pixel[0], pixel[1], pixel[2], pixel[3]];
        let chroma = r.max(g).max(b) - r.min(g).min(b);
        if a < 128 || chroma < 24 { continue; }
        let key = (usize::from(r >> 5) << 6) | (usize::from(g >> 5) << 3) | usize::from(b >> 5);
        let bin = &mut bins[key];
        bin[0] += u32::from(chroma);
        for i in 1..4 { bin[i] += u32::from(pixel[i - 1]) * u32::from(chroma); }
    }
    let &[weight, r, g, b] = bins.iter().max_by_key(|bin| bin[0])?;
    if weight == 0 { return None; }
    let channels = [r, g, b].map(|v| (v / weight) as f32);
    let [r, g, b] = channels;
    let low = r.min(g).min(b);
    let range = r.max(g).max(b) - low;
    if range == 0.0 { return None; }
    let hue = channels.map(|v| (v - low) / range);
    let luma = 0.213 * hue[0] + 0.715 * hue[1] + 0.072 * hue[2];
    let floor = ((168.0 - 245.0 * luma) / (1.0 - luma)).clamp(72.0, 168.0);
    let [r, g, b] = hue.map(|v| (floor + (245.0 - floor) * v).round() as u8);
    Some(Color::from_rgb_u8(r, g, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monochrome_and_transparent_covers_use_the_standard_theme() {
        assert_eq!(accent(&[0, 0, 0, 255, 255, 250, 255, 255, 255, 0, 0, 0]), None);
    }

    #[test]
    fn custom_accent_stays_visible_on_light_and_dark_panels() {
        let black = Color::from_rgb_u8(0, 0, 0);
        let white = Color::from_rgb_u8(255, 255, 255);
        assert!(readable(white, true).red() <= 110);
        assert!(readable(black, false).green() >= 135);
        let turquoise = Color::from_rgb_u8(12, 218, 174);
        assert_eq!(readable(turquoise, false), turquoise);
        let light = readable(turquoise, true);
        assert!(light.green() > light.blue() && light.blue() > light.red());
    }

    #[test]
    fn dark_dominant_color_stays_vivid_and_legible() {
        let blue = accent(&[0, 0, 90, 255, 0, 0, 90, 255, 100, 0, 0, 255]).unwrap();
        assert!(blue.blue() > blue.red() && blue.blue() > blue.green());
        assert!(blue.red() > 130 && blue.green() > 130);
        let green = accent(&[0, 255, 0, 255]).unwrap();
        assert!(green.green() > green.red() && green.green() > green.blue());
    }
}
