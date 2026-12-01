#[cfg_attr(not(target_os = "android"), allow(dead_code))]
mod play;

#[cfg(target_os = "android")]
slint::include_modules!();

/// Slint calls this on its own thread. The Java activity starts the foreground
/// service on the main thread before `super.onCreate`, so this function may block.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("HomeMusic"),
    );
    // `init` takes ownership of the activity handle. Copy the files dir first.
    let files = app.internal_data_path().unwrap_or_else(|| {
        std::path::PathBuf::from("/data/data/app.homemusic.playtest/files")
    });
    if let Err(error) = slint::android::init(app) {
        log::error!("slint init: {error}");
        return;
    }
    if let Err(error) = run(files) {
        log::error!("playtest: {error}");
    }
}

#[cfg(target_os = "android")]
fn run(files_dir: std::path::PathBuf) -> Result<(), String> {
    use std::sync::Arc;
    use std::time::Duration;

    let engine = Arc::new(play::Engine::open(false)?);
    let tone = play::write_tone(&files_dir)?;
    log::info!("tone {}", tone.display());
    if let Err(error) = engine.play_file(&tone.to_string_lossy(), true) {
        engine.set_status(format!("не запустилось: {error}"));
        log::error!("play tone: {error}");
    }

    let watcher = Arc::clone(&engine);
    std::thread::Builder::new()
        .name("mpv-watch".into())
        .spawn(move || loop {
            watcher.poll_events();
            log::info!(
                "pos={:.3} dur={:.3} paused={} {}",
                watcher.position(),
                watcher.duration(),
                watcher.paused(),
                watcher.status()
            );
            std::thread::sleep(Duration::from_secs(1));
        })
        .map_err(|error| error.to_string())?;

    let ui = AppWindow::new().map_err(|error| error.to_string())?;
    ui.set_status(engine.status().into());

    let pause_player = Arc::clone(&engine);
    ui.on_toggle_pause(move || {
        let next = !pause_player.paused();
        if let Err(error) = pause_player.set_paused(next) {
            pause_player.set_status(format!("пауза: {error}"));
            log::error!("pause: {error}");
        }
    });

    let url_player = Arc::clone(&engine);
    ui.on_play_url(move |address| {
        let address = address.trim().to_string();
        if address.is_empty() {
            return;
        }
        if let Err(error) = url_player.play_file(&address, false) {
            url_player.set_status(format!("адрес: {error}"));
            log::error!("play url: {error}");
        }
    });

    let ui_weak = ui.as_weak();
    let tick = Arc::clone(&engine);
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(500),
        move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            ui.set_position(
                format!(
                    "{} / {}",
                    play::clock(tick.position()),
                    play::clock(tick.duration())
                )
                .into(),
            );
            ui.set_paused(tick.paused());
            ui.set_status(tick.status().into());
        },
    );

    ui.run().map_err(|error| error.to_string())?;
    Ok(())
}
