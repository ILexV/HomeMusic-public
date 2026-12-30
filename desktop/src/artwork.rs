//! Only the playing cover drives the palette, never thumbnails arriving for the library.
use slint::{Color, ComponentHandle, Image};

use crate::{AppWindow, ExploreWindow, Theme, ToolsWindow};

pub(super) fn bind(ui: &AppWindow, tools: &ToolsWindow, explore: &ExploreWindow, adaptive: bool) {
    let player = ui.as_weak();
    let settings = tools.as_weak();
    let browser = explore.as_weak();
    tools.on_change_theme(move |enabled| {
        if let (Some(ui), Some(tools), Some(explore)) = (player.upgrade(), settings.upgrade(), browser.upgrade()) {
            ui.global::<Theme>().set_adaptive(enabled);
            tools.global::<Theme>().set_adaptive(enabled);
            explore.global::<Theme>().set_adaptive(enabled);
            ui.invoke_refresh_art();
        }
    });
    let player = ui.as_weak();
    let settings = tools.as_weak();
    let browser = explore.as_weak();
    ui.on_refresh_art(move || {
        let (Some(ui), Some(tools), Some(explore)) = (player.upgrade(), settings.upgrade(), browser.upgrade()) else { return };
        let adaptive = ui.global::<Theme>().get_adaptive();
        let full = ui.get_music_mode();
        let pixels = (ui.get_has_cover() && (adaptive || full)).then(|| ui.get_cover().to_rgba8()).flatten();
        let color = pixels.as_ref().filter(|_| adaptive).and_then(|p| accent(p.as_bytes())).unwrap_or_default();
        ui.global::<Theme>().set_art_color(color);
        tools.global::<Theme>().set_art_color(color);
        explore.global::<Theme>().set_art_color(color);
        ui.set_backdrop(pixels.filter(|_| full).and_then(|p| {
            let source = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(p.width(), p.height(), p.as_bytes())?;
            let small = image::imageops::thumbnail(&source, 24, 24);
            let blurred = image::imageops::blur(&small, 2.5);
            Some(Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(blurred.as_raw(), 24, 24)))
        }).unwrap_or_default());
    });
    tools.invoke_change_theme(adaptive);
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
    fn dark_dominant_color_stays_vivid_and_legible() {
        let blue = accent(&[0, 0, 90, 255, 0, 0, 90, 255, 100, 0, 0, 255]).unwrap();
        assert!(blue.blue() > blue.red() && blue.blue() > blue.green());
        assert!(blue.red() > 130 && blue.green() > 130);
        let green = accent(&[0, 255, 0, 255]).unwrap();
        assert!(green.green() > green.red() && green.green() > green.blue());
    }
}
