//! Sample the player locally. Send playback priority without queue or recording data.
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};

use crate::{feature_context::Context, ResourceMonitor, ResourceSeries, SignalWave, StudioWindow};

const LIMIT: usize = 240;
const INTERVAL: Duration = Duration::from_secs(15);
const MIB: f64 = 1048576.;

#[derive(Default)]
struct Counters { seconds: Option<f64>, rss: Option<f64>, free: Option<f64> }

#[cfg(target_os = "linux")]
fn counters() -> Counters {
    let pages = std::fs::read_to_string("/proc/self/statm").ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<f64>().ok());
    // SAFETY: read time only if clock_gettime successfully initialized it.
    unsafe {
        let mut time = std::mem::zeroed();
        Counters {
            seconds: (libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) == 0)
                .then(|| time.tv_sec as f64 + time.tv_nsec as f64 / 1e9),
            rss: pages.map(|n| n * libc::sysconf(libc::_SC_PAGESIZE) as f64),
            free: crate::offline::available(&crate::paths::dir()).map(|v| v as f64),
        }
    }
}

#[cfg(windows)]
fn counters() -> Counters {
    use windows_sys::Win32::{Foundation::FILETIME,
        System::{ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS}, Threading::{GetCurrentProcess, GetProcessTimes}}};
    let ticks = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
    // SAFETY: valid pseudo-handle; all pointers are local writable outputs.
    unsafe {
        let process = GetCurrentProcess();
        let mut info: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        let [mut start, mut end, mut kernel, mut user] = [FILETIME::default(); 4];
        Counters {
            seconds: (GetProcessTimes(process, &mut start, &mut end, &mut kernel, &mut user) != 0)
                .then(|| (ticks(kernel) + ticks(user)) as f64 / 1e7),
            rss: (K32GetProcessMemoryInfo(process, &mut info, size_of::<PROCESS_MEMORY_COUNTERS>() as u32) != 0)
                .then_some(info.WorkingSetSize as f64),
            free: crate::offline::available(&crate::paths::dir()).map(|v| v as f64),
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn counters() -> Counters { Counters::default() }

fn series(name: &str, unit: &str, divisor: f64, points: impl Iterator<Item = Option<f64>>) -> ResourceSeries {
    let mut values: Vec<f32> = points.map(|n| n.filter(|v| v.is_finite() && *v >= 0.)
        .map_or(-1., |v| (v / divisor) as f32)).collect();
    let peak = values.iter().copied().fold(-1., f32::max);
    let value = |v: f32| if v < 0. { "—".to_owned() } else { format!("{v:.1} {unit}") };
    let latest = value(values.last().copied().unwrap_or(-1.));
    if peak > 0. { for v in &mut values { *v /= peak; } }
    ResourceSeries { title: name.into(), latest: latest.into(), peak: value(peak).into(),
        values: ModelRc::new(VecModel::from(values)) }
}

fn remote(window: &StudioWindow, json: Value) {
    let m = window.global::<ResourceMonitor>();
    let Some(rows) = json["history"].as_array().filter(|r| !r.is_empty() && r.len() <= LIMIT) else {
        m.set_status("На Хабе пока нет измерений".into());
        return;
    };
    let sample = &rows[rows.len() - 1];
    let model = &sample["analysis"];
    let status = match model["state"].as_str() {
        None => "Аудиоанализ отключён",
        Some("unavailable" | "error") => "Сервис анализа недоступен",
        _ if model["background_paused"] == true => "Фоновый анализ приостановлен",
        _ if model["busy"] == true => "Идёт анализ",
        _ if model["model_process_alive"] == true => "Аудиомодель в памяти",
        _ => "Аудиомодель выгружена",
    };
    m.set_status(format!("{status} · {} замеров Хаба", rows.len()).into());
    let get = |name, unit, scale, key: &str| series(name, unit, scale, rows.iter().map(|s| s.pointer(key)?.as_f64()));
    m.set_hub(ModelRc::new(VecModel::from(vec![
        get("Хаб · процессор", "%", 1., "/cpu_percent"), get("Хаб · память", "МиБ", MIB, "/rss_bytes"),
        get("Хаб · свободно", "ГиБ", 1024. * MIB, "/disk/data/free_bytes"),
        get("Анализ · память", "МиБ", MIB, "/analysis/rss_bytes"),
        get("Модель · память", "МиБ", MIB, "/analysis/model_rss_bytes"),
        get("Музыка · свободно", "ГиБ", 1024. * MIB, "/disk/music/free_bytes"),
    ])));
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Timer {
    let timer = Timer::default();
    let ui = ctx.ui.upgrade().unwrap();
    let target = ui.as_weak();
    ui.global::<SignalWave>().on_moments(move || {
        if let Some(ui) = target.upgrade() { ui.invoke_open_studio(4); }
    });
    let setting = crate::paths::dir().join("wave-color");
    let enabled = std::fs::read(&setting).as_deref().ok() != Some(b"0");
    ui.global::<SignalWave>().set_colored(enabled);
    let panel = window.global::<ResourceMonitor>();
    panel.set_colored(enabled);
    let target = ui.as_weak();
    let weak = window.as_weak();
    panel.on_color(move |on| {
        let (Some(ui), Some(w)) = (target.upgrade(), weak.upgrade()) else { return };
        let m = w.global::<ResourceMonitor>();
        if crate::playback_session::atomic_write(&setting, if on { b"1" } else { b"0" }).is_err() {
            m.set_status("Не удалось сохранить цвет волны".into());
            return;
        }
        ui.global::<SignalWave>().set_colored(on);
        m.set_colored(on);
    });
    let weak = window.as_weak();
    let ctx = ctx.clone();
    let mut history = VecDeque::with_capacity(LIMIT);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut pending = false;
    let mut last = None;
    let mut ping: Option<Instant> = None;
    let mut fetch: Option<Instant> = None;
    let mut visible = false;
    let mut sampled: Option<Instant> = None;
    timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
        let Some(w) = weak.upgrade() else { return };
        let m = w.global::<ResourceMonitor>();
        let now = Instant::now();
        let open = w.get_page() == 12 && w.window().is_visible() && !w.window().is_minimized();
        let sample = sampled.is_none_or(|time| now - time >= INTERVAL);
        if sample {
            let data = counters();
            let cpu = data.seconds.and_then(|cpu| last.replace((cpu, now)).map(|(prev, t)| 100. * (cpu - prev) / (now - t).as_secs_f64()));
            sampled = Some(now);
            if history.len() == LIMIT { history.pop_front(); }
            history.push_back([cpu, data.rss, data.free]);
        }
        if open && (!visible || sample) {
            m.set_local(ModelRc::new(VecModel::from(vec![
                series("Плеер · процессор", "%", 1., history.iter().map(|v| v[0])),
                series("Плеер · память", "МиБ", MIB, history.iter().map(|v| v[1])),
                series("Плеер · свободно", "ГиБ", 1024. * MIB, history.iter().map(|v| v[2])),
            ])));
        }
        visible = open;
        if let Ok(result) = rx.try_recv() {
            pending = false;
            match result {
                Some(Ok(data)) => remote(&w, data),
                Some(Err(e)) => { m.set_hub(Default::default()); m.set_status(format!("Для метрик Хаба нужен доступ администратора · {e}").into()); }
                None => {}
            }
        }
        let send = ctx.player.borrow().snapshot().playing && ping.is_none_or(|t| now - t >= INTERVAL);
        let read = open && fetch.is_none_or(|t| now - t >= INTERVAL);
        if pending || (!send && !read) { return; }
        if ctx.config.user.is_empty() {
            if read { m.set_status("Войдите в Хаб, чтобы увидеть серверные метрики".into()); fetch = Some(now); }
            return;
        }
        if send { ping = Some(now); }
        if read { fetch = Some(now); }
        pending = true;
        let client = Arc::clone(&ctx.hub.hub);
        let tx = tx.clone();
        std::thread::spawn(move || {
            if send { let _ = client.send("POST", "/api/resources/activity", None); }
            let _ = tx.send(read.then(|| client.send("GET", "/api/resources", None)));
        });
    });
    timer
}
