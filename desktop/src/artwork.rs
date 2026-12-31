//! Only the playing cover drives the palette, never thumbnails arriving for the library.
pub(super) mod collage;

use slint::{Color, ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};

use crate::{AppWindow, Appearance, ExploreWindow, Theme, ToolsWindow};

// A player selection may already be queued behind a full shelf of thumbnails.
// Move that request ahead rather than issuing a duplicate download.
pub(super) enum CoverJob {
    Fetch(String),
    Promote(String),
}

pub(super) fn next_cover(
    jobs: &std::sync::mpsc::Receiver<CoverJob>,
    backlog: &mut std::collections::VecDeque<String>,
) -> Option<String> {
    loop {
        let first = if backlog.is_empty() { Some(jobs.recv().ok()?) } else { None };
        for job in first.into_iter().chain(jobs.try_iter()) {
            match job {
                CoverJob::Fetch(id) => backlog.push_back(id),
                CoverJob::Promote(id) => {
                    if let Some(index) = backlog.iter().position(|other| other == &id) {
                        backlog.remove(index);
                        backlog.push_front(id);
                    }
                }
            }
        }
        if !backlog.is_empty() { return backlog.pop_front(); }
    }
}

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
                || (look.speed == 0 && previous.speed != 0)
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
    let hold = slint::Timer::default();
    ui.on_refresh_art(move || {
        let Some(ui) = player.upgrade() else { return };
        let theme = ui.global::<Theme>();
        let look = theme.get_look();
        let cover = ui.get_cover();
        // Shell metadata and notifications must lose the old image immediately.
        // Only the on-screen transition can bridge a short asynchronous cache miss.
        if cover.size().width == 0 && ui.get_has_track() && look.speed > 0 && theme.get_held_cover().size().width > 0 {
            if !hold.running() {
                let player = ui.as_weak();
                hold.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(450), move || {
                    let Some(ui) = player.upgrade() else { return };
                    if ui.get_cover().size().width == 0 {
                        ui.global::<Theme>().set_held_cover(Image::default());
                        ui.invoke_refresh_art();
                    }
                });
            }
            return;
        }
        hold.stop();
        theme.set_held_cover(cover.clone());
        let pixels = (look.adaptive || ui.get_music_mode()).then(|| cover.to_rgba8()).flatten();
        let colors = pixels.as_ref().filter(|_| look.adaptive).and_then(|p| palette(p.as_bytes()));
        let (accent, glow) = colors.unwrap_or((look.accent, look.accent));
        ui.set_art_tinted(colors.is_some());
        ui.set_art_color(readable(accent, theme.get_light()));
        theme.set_glow_color(readable(glow, theme.get_light()));
        ui.set_backdrop(pixels.as_ref().filter(|_| look.blur > 0)
            .and_then(|p| blur(p, look.blur as f32 / 20.0)).unwrap_or_default());
    });
    tools.set_look(look);
    tools.invoke_change_appearance(look);
}

fn blur(p: &SharedPixelBuffer<Rgba8Pixel>, sigma: f32) -> Option<Image> {
    let source = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(p.width(), p.height(), p.as_bytes())?;
    let small = image::imageops::thumbnail(&source, 24, 24);
    let blurred = image::imageops::blur(&small, sigma);
    Some(Image::from_rgba8(SharedPixelBuffer::clone_from_slice(blurred.as_raw(), 24, 24)))
}

pub(super) fn select_portrait(theme: Theme<'_>, hub: &crate::HubState, key: &str) {
    if theme.get_portrait_key() == key { return; }
    theme.set_portrait_key(key.into());
    let image = if key.is_empty() { None } else { crate::home::request_art(hub, key) };
    set_portrait(theme, image.unwrap_or_default());
}

fn set_portrait(theme: Theme<'_>, image: Image) {
    let mist = image.to_rgba8().and_then(|p| blur(&p, 3.0)).unwrap_or_default();
    theme.set_portrait_mist(mist);
    theme.set_portrait(image);
}

pub(super) fn received_portrait(theme: Theme<'_>, key: &str, image: &Image) {
    if theme.get_portrait_key() == key { set_portrait(theme, image.clone()); }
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
fn palette(rgba: &[u8]) -> Option<(Color, Color)> {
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
    let primary = shade(*bins.iter().max_by_key(|bin| bin[0])?)?;
    // Favor a substantial second hue over isolated bright pixels. No invented
    // complementary color on a sleeve with only one hue.
    let secondary = bins.iter().filter_map(|&bin| {
        let color = shade(bin)?;
        let distance = u64::from(primary.red().abs_diff(color.red()))
            + u64::from(primary.green().abs_diff(color.green()))
            + u64::from(primary.blue().abs_diff(color.blue()));
        Some((distance * u64::from(bin[0]), color))
    }).max_by_key(|&(score, _)| score)?.1;
    Some((primary, secondary))
}

fn shade([weight, r, g, b]: [u32; 4]) -> Option<Color> {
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
    fn playing_cover_passes_queued_thumbnails_but_never_duplicates_an_active_fetch() {
        use CoverJob::*;
        let (tx, rx) = std::sync::mpsc::channel();
        for job in [Fetch("one".into()), Fetch("two".into()), Promote("two".into())] {
            tx.send(job).unwrap();
        }
        let mut backlog = std::collections::VecDeque::new();
        assert_eq!(next_cover(&rx, &mut backlog).as_deref(), Some("two"));
        tx.send(Promote("two".into())).unwrap();
        drop(tx);
        assert_eq!(next_cover(&rx, &mut backlog).as_deref(), Some("one"));
        assert_eq!(next_cover(&rx, &mut backlog), None);
    }

    #[test]
    fn delayed_artist_photo_cannot_overwrite_another_selection() {
        let (ui, _) = crate::tests::offscreen_player();
        let photo = Image::from_rgba8(SharedPixelBuffer::clone_from_slice(&[255_u8, 200, 0, 255], 1, 1));
        ui.global::<Theme>().set_portrait_key("second".into());
        received_portrait(ui.global::<Theme>(), "first", &photo);
        assert_eq!(ui.global::<Theme>().get_portrait().size().width, 0);
        received_portrait(ui.global::<Theme>(), "second", &photo);
        assert_eq!(ui.global::<Theme>().get_portrait().size().width, 1);
        assert!(ui.global::<Theme>().get_portrait_mist().size().width > 0);
    }

    #[test]
    fn cover_grace_does_not_leak_to_metadata_or_erase_the_next_track() {
        let (ui, advance) = crate::tests::offscreen_player();
        let tools = ToolsWindow::new().unwrap();
        let explore = ExploreWindow::new().unwrap();
        bind(&ui, &tools, &explore, Appearance::default());
        ui.set_has_track(true);
        let show = |cover| { ui.set_cover(cover); ui.invoke_refresh_art(); };
        let cover = |pixel: [u8; 4]| Image::from_rgba8(SharedPixelBuffer::clone_from_slice(&pixel, 1, 1));
        show(cover([255, 0, 0, 255]));
        let first = ui.get_art_color();
        show(Image::default());
        advance(150);
        assert_eq!(ui.get_cover().size().width, 0);
        assert_eq!(ui.get_art_color(), first);
        show(cover([0, 0, 255, 255]));
        advance(600);
        assert!(ui.get_art_color().blue() > ui.get_art_color().red());
        show(Image::default());
        advance(600);
        assert!(!ui.get_art_tinted());
        assert_eq!(ui.get_backdrop().size().width, 0);
        assert_eq!(ui.global::<Theme>().get_held_cover().size().width, 0);
        show(cover([255, 0, 0, 255]));
        tools.invoke_change_appearance(Appearance { speed: 0, ..Appearance::default() });
        show(Image::default());
        assert!(!ui.get_art_tinted());
    }

    #[test]
    fn monochrome_and_transparent_covers_use_the_standard_theme() {
        assert_eq!(palette(&[0, 0, 0, 255, 255, 250, 255, 255, 255, 0, 0, 0]), None);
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
        let (blue, red) = palette(&[0, 0, 90, 255, 0, 0, 90, 255, 100, 0, 0, 255]).unwrap();
        assert!(red.red() > red.blue());
        assert!(blue.blue() > blue.red() && blue.blue() > blue.green());
        assert!(blue.red() > 130 && blue.green() > 130);
        let (green, second) = palette(&[0, 255, 0, 255, 255, 0, 0, 0]).unwrap();
        assert_eq!(green, second);
        assert!(green.green() > green.red() && green.green() > green.blue());
    }
}
