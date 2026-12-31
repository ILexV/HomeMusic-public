use std::collections::BTreeMap;
use std::path::Path;

use crate::audio_output::{Kind, Output};
use crate::eq::{self, Settings};
use crate::playback_session::atomic_write;

#[derive(Clone, Default, Debug, PartialEq)]
pub(super) struct Profile {
    pub curve: Settings,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Profiles {
    pub active: usize,
    pub automatic: bool,
    pub curves: [Profile; 3],
    assigned: BTreeMap<String, usize>,
    pub volumes: BTreeMap<String, f32>,
    pub remember_volume: bool,
    pub pause_headphones: bool,
    pub resume_headphones: bool,
}

pub(super) const NAMES: [&str; 3] = ["Наушники", "Колонки", "Автомобиль"];

impl Profiles {
    pub fn initial(current: Settings) -> Self {
        // Until auto-switching is explicitly enabled, retain the existing window EQ.
        Self { active: 1, automatic: false, assigned: BTreeMap::new(),
            volumes: BTreeMap::new(), remember_volume: true, pause_headphones: true, resume_headphones: false,
            curves: [Profile::default(), Profile { curve: current, model: String::new() }, Profile::default()] }
    }

    pub fn select(&mut self, output: Option<&Output>) {
        if !self.automatic { return; }
        let Some(o) = output else { return };
        if let Some(&index) = self.assigned.get(&o.id) {
            self.active = index;
        } else if let Some(kind) = o.kind {
            self.active = match kind { Kind::Headphones => 0, Kind::Speakers => 1, Kind::Car => 2 };
        }
    }

    pub fn choose(&mut self, index: usize, output: Option<&Output>) {
        self.active = index;
        if let Some(o) = output.filter(|_| self.automatic) {
            self.assigned.insert(o.id.clone(), index);
        }
    }

    pub fn assigned(&self, output: &Output) -> bool { self.assigned.contains_key(&output.id) }

    pub fn forget(&mut self, output: &Output) {
        self.assigned.remove(&output.id);
        self.select(Some(output));
    }

    pub fn disconnected(&self, previous: Option<&Output>, next: Option<&Output>) -> bool {
        self.pause_headphones && previous.is_some_and(|o| {
            let headphones = self.assigned.get(&o.id).map_or(o.kind == Some(Kind::Headphones), |n| *n == 0);
            headphones && !next.is_some_and(|new| new.id == o.id)
        })
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let profiles = self.curves.each_ref().map(|p| (p.curve.enabled, p.curve.preamp, p.curve.bands, &p.model));
        let bytes = serde_json::to_vec(&serde_json::json!({
            "version": 1, "active": self.active, "automatic": self.automatic,
            "profiles": profiles, "devices": self.assigned,
            "volumes": self.volumes, "remember_volume": self.remember_volume, "pause_headphones": self.pause_headphones,
            "resume_headphones": self.resume_headphones,
        })).map_err(|e| e.to_string())?;
        atomic_write(path, &bytes).map_err(|e| format!("Не удалось сохранить профили EQ: {e}"))
    }

    pub fn load(path: &Path, current: Settings) -> Result<Self, String> {
        let bytes = match std::fs::read(path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::initial(current)),
            Err(e) => return Err(format!("Не удалось прочитать профили EQ: {e}")),
        };
        const BAD: &str = "Некорректный файл eq-profiles.json. Автосохранение профилей отключено.";
        let mut data: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| BAD)?;
        if data["version"] != 1 { return Err(BAD.into()); }
        let active = data["active"].as_u64().filter(|i| *i < 3).ok_or(BAD)? as usize;
        let automatic = data["automatic"].as_bool().ok_or(BAD)?;
        let assigned: BTreeMap<String, usize> = serde_json::from_value(data["devices"].take()).map_err(|_| BAD)?;
        let rows: [(bool, f32, [f32; 10], String); 3] = serde_json::from_value(data["profiles"].take()).map_err(|_| BAD)?;
        if assigned.values().any(|i| *i >= 3) || rows.iter().any(|(_, preamp, bands, model)| {
            model.len() > 2048 || model.chars().any(char::is_control) ||
                std::iter::once(preamp).chain(bands).any(|db| !(eq::MIN_DB..=eq::MAX_DB).contains(db))
        }) { return Err(BAD.into()); }
        let curves = rows.map(|(enabled, preamp, bands, model)| Profile { curve: Settings { enabled, preamp, bands }, model });
        let volumes: BTreeMap<String, f32> = if data.get("volumes").is_some() {
            serde_json::from_value(data["volumes"].take()).map_err(|_| BAD)?
        } else { BTreeMap::new() };
        if volumes.values().any(|v| !(0.0..=1.0).contains(v)) { return Err(BAD.into()); }
        Ok(Self { active, automatic, assigned, curves, volumes,
            remember_volume: data["remember_volume"].as_bool().unwrap_or(true),
            pause_headphones: data["pause_headphones"].as_bool().unwrap_or(true),
            resume_headphones: data["resume_headphones"].as_bool().unwrap_or(false) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn output(id: &str, kind: Option<Kind>) -> Output {
        Output { id: id.into(), name: "Bluetooth".into(), kind }
    }
    #[test]
    fn auto_switch_remembers_curves_and_manual_assignment_by_endpoint_not_name() {
        let previous = Settings { enabled: true, preamp: -4., bands: [1.; 10] };
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("eq.json");
        let mut p = Profiles::load(&path, previous).unwrap();
        let phones = output("a", Some(Kind::Headphones));
        let car = output("b", Some(Kind::Speakers));
        p.select(Some(&phones));
        assert_eq!(p.curves[p.active].curve, previous);
        p.automatic = true;
        p.select(Some(&phones));
        p.curves[p.active].curve.bands[0] = 3.;
        p.curves[p.active].model = "Headphones · Studio".into();
        p.choose(2, Some(&car));
        p.curves[2].curve.bands[4] = -2.;
        p.save(&path).unwrap();
        let mut p = Profiles::load(&path, Settings::default()).unwrap();
        p.select(Some(&phones));
        assert_eq!(p.curves[p.active].curve.bands[0], 3.);
        p.select(Some(&car));
        p.select(Some(&output("unknown", None)));
        p.select(None);
        assert_eq!(p.curves[p.active].curve.bands[4], -2.);
        p.forget(&car);
        assert_eq!(p.curves[p.active].curve, previous);
        p.select(Some(&output("c", Some(Kind::Car))));
        assert_eq!(p.active, 2);
    }

    #[test]
    fn headphone_disconnect_obeys_manual_kind_and_never_triggers_on_first_probe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut p = Profiles::initial(Settings::default());
        let headset = output("usb", Some(Kind::Speakers));
        let speakers = output("built-in", Some(Kind::Speakers));
        p.automatic = true;
        p.choose(0, Some(&headset));
        p.pause_headphones = false;
        assert!(!p.disconnected(Some(&headset), None));
        p.pause_headphones = true;
        p.remember_volume = true;
        p.resume_headphones = true;
        p.volumes.insert(headset.id.clone(), 0.2);
        p.volumes.insert(speakers.id.clone(), 0.6);
        p.save(&path).unwrap();
        let restored = Profiles::load(&path, Settings::default()).unwrap();
        assert!(restored.disconnected(Some(&headset), Some(&speakers)));
        assert!(restored.resume_headphones);
        assert!(restored.disconnected(Some(&headset), None));
        assert!(!restored.disconnected(None, Some(&headset)));
        assert!(!restored.disconnected(Some(&headset), Some(&headset)));
        assert!(!restored.disconnected(Some(&speakers), Some(&headset)));
        assert_eq!(restored.volumes["usb"], 0.2);
        assert_eq!(restored.volumes["built-in"], 0.6);
    }

    #[test]
    fn invalid_saved_device_cannot_index_a_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("eq.json");
        let mut p = Profiles::initial(Settings::default());
        p.assigned.insert("bad".into(), 3);
        p.save(&path).unwrap();
        assert!(Profiles::load(&path, Settings::default()).is_err());
    }
}
