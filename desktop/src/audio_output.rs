//! Follow the system playback default used by mpv. Unknown outputs still have an
//! identity for manual profile assignments; a missing default has none.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod wasapi;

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

/// Run on the polling worker, not on the UI thread.
pub(crate) fn detect() -> Option<Output> {
    #[cfg(target_os = "linux")]
    { linux::detect() }
    #[cfg(windows)]
    { wasapi::detect() }
    #[cfg(not(any(target_os = "linux", windows)))]
    { None }
}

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
