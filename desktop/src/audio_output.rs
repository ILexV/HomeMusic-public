//! Keep the profile identity (including a jack) separate from mpv's AO selector.
//! An absent default is not the first available speaker.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod wasapi;

// mpv's audio-out-params describes the AO buffer. WASAPI may repack an s32
// buffer to PCM24, so keep the actual WAVEFORMAT reported by that same client.
// Never infer the active format from a default device or its shared mix format.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WasapiFormat {
    pub exclusive: bool,
    pub rate: u32,
    pub bits: u8,
    pub valid: u8,
}

#[cfg(any(windows, test))]
impl WasapiFormat {
    pub fn parse(line: &str) -> Option<Self> {
        let (_, wave) = line.trim().strip_prefix("Accepted as ")?.split_once(" -> ")?;
        let (wave, mode) = wave.rsplit_once("hz ")?;
        let exclusive = match mode { "(exclusive)" => true, "(shared)" => false, _ => return None };
        let (wave, rate) = wave.rsplit_once(" bits) @ ")?;
        let (_, depth) = wave.rsplit_once('(')?;
        let (bits, valid) = depth.split_once('/')?;
        let (bits, valid, rate) = (bits.parse().ok()?, valid.parse().ok()?, rate.parse().ok()?);
        if rate == 0 || valid == 0 || valid > bits { return None; }
        Some(Self { exclusive, rate, bits, valid })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Output {
    pub id: String,
    pub name: String,
    pub kind: Option<Kind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Headphones,
    Speakers,
    Car,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Route {
    pub output: Output,
    pub device: String,
    #[cfg(target_os = "linux")]
    pub pulse_index: Option<u32>,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct Inventory {
    pub routes: Vec<Route>,
    pub default: Option<String>,
}

impl Inventory {
    pub fn find(&self, id: Option<&str>) -> Option<&Route> {
        let id = id.or(self.default.as_deref())?;
        self.routes.iter().find(|r| r.output.id == id)
    }
}

/// None: monitoring unavailable; Some(empty): the system reports no sinks.
pub(crate) fn detect() -> Option<Inventory> {
    #[cfg(target_os = "linux")]
    { linux::detect() }
    #[cfg(windows)]
    { wasapi::detect() }
    #[cfg(not(any(target_os = "linux", windows)))]
    { None }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::Subscription;

// Use whole words: "car" in "soundcard" or "Scarlett" isn't a car. Neither
// a Bluetooth transport/profile nor an analog or digital connector implies a kind.
fn named_kind(text: &str) -> Option<Kind> {
    let text = text.to_lowercase();
    let mut kind = None;
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        match word {
            "car" | "carplay" | "carkit" | "caraudio" | "автомобиль" | "автомагнитола" => {
                return Some(Kind::Car);
            }
            "headphone" | "headphones" | "headset" | "earphones" | "earbuds" | "airpods"
            | "наушники" | "гарнитура" => kind = Some(Kind::Headphones),
            "speaker" | "speakers" | "soundbar" | "динамик" | "динамики" | "колонки" | "колонка"
            | "громкоговоритель" | "громкоговорители" if kind.is_none() => kind = Some(Kind::Speakers),
            _ => {}
        }
    }
    kind
}

// Windows EndpointFormFactor (mmdeviceapi.h). Generic USB and Bluetooth
// drivers can call everything "Speakers" or "Headphones", including car kits.
#[cfg(any(windows, test))]
fn endpoint_kind(name: &str, form: Option<u32>) -> Option<Kind> {
    match (named_kind(name), form) {
        (Some(Kind::Car), _) => Some(Kind::Car),
        (Some(Kind::Headphones), _) | (_, Some(3 | 5)) => Some(Kind::Headphones),
        (_, Some(1)) => Some(Kind::Speakers),
        (kind, _) => kind,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasapi_only_reports_accepted_wire_format_not_probes_or_buffer_width() {
        let accepted = "Accepted as stereo s32 @ 96000hz -> stereo s32 (32/24 bits) @ 96000hz (exclusive)\n";
        assert_eq!(WasapiFormat::parse(accepted), Some(WasapiFormat {
            exclusive: true, rate: 96_000, bits: 32, valid: 24,
        }));
        assert!(!WasapiFormat::parse(&accepted.replace("exclusive", "shared")).unwrap().exclusive);
        assert!(WasapiFormat::parse(&accepted.replace("32/24", "24/32")).is_none());
        assert!(WasapiFormat::parse("Trying stereo s32 (32/24 bits) @ 96000hz (exclusive) -> ok").is_none());
    }

    #[test]
    fn endpoint_form_factor_supplements_localized_and_generic_driver_names() {
        assert_eq!(endpoint_kind("WH-1000XM4", Some(5)), Some(Kind::Headphones));
        assert_eq!(endpoint_kind("Realtek(R) Audio", Some(1)), Some(Kind::Speakers));
        assert_eq!(endpoint_kind("Наушники (USB Audio)", None), Some(Kind::Headphones));
        assert_eq!(endpoint_kind("Динамики (USB Headset)", Some(1)), Some(Kind::Headphones));
        assert_eq!(endpoint_kind("Headphones (CAR MULTIMEDIA Stereo)", Some(3)), Some(Kind::Car));
    }

    #[test]
    fn neither_connectors_nor_substrings_are_profiles() {
        assert_eq!(endpoint_kind("DELL U2720Q (HDMI)", Some(9)), None);
        assert_eq!(endpoint_kind("Focusrite Scarlett 2i2 USB Soundcard", Some(2)), None);
        assert_eq!(named_kind("bluez_output.88_52_35_00_E9_A1.a2dp-sink"), None);
    }
}
