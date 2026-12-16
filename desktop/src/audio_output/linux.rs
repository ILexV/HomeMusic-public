use super::{named_kind, Kind, Output};
use serde_json::Value;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(super) fn detect() -> Option<Output> {
    // Includes pipewire-pulse. Use the C locale so older pactl versions that
    // predate JSON and get-default-sink can be queried the same way.
    let deadline = Instant::now() + Duration::from_millis(500);
    let pulse = || {
        let info = command("pactl", &["info"], deadline)?;
        let default = field(&info, "Default Sink:")?;
        pulse_sink(default, &command("pactl", &["list", "sinks"], deadline)?)
    };
    pulse().or_else(|| {
        let deadline = Instant::now() + Duration::from_millis(500);
        let node = command("wpctl", &["inspect", "@DEFAULT_AUDIO_SINK@"], deadline)?;
        // Route is a parameter of the parent device, not a property of the node.
        let device = property(&node, "device.id")
            .filter(|id| id.parse::<u32>().is_ok())
            .and_then(|id| command("pw-dump", &[id], deadline))
            .and_then(|json| serde_json::from_str::<Value>(&json).ok());
        pipewire_sink(&node, device.as_ref())
    })
}

// Limit both wall time and bytes, including if the server stalls halfway
// through a response. Drain while the child runs, and always reap it.
fn command(program: &str, args: &[&str], deadline: Instant) -> Option<String> {
    if Instant::now() >= deadline { return None; }
    let (mut reader, writer) = UnixStream::pair().ok()?;
    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(OwnedFd::from(writer))
        .stderr(Stdio::null())
        .spawn().ok()?;
    let result = (|| {
        let mut data = Vec::new();
        let mut buf = [0; 8192];
        loop {
            reader.set_read_timeout(Some(deadline.checked_duration_since(Instant::now())?)).ok()?;
            let n = reader.read(&mut buf).ok()?;
            if n == 0 { break; }
            if data.len() + n > 512 * 1024 { return None; }
            data.extend_from_slice(&buf[..n]);
        }
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().ok()? {
                return status.success().then_some(data);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        None
    })();
    if result.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    String::from_utf8(result?).ok()
}

fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|line| line.trim_start().strip_prefix(key))
        .map(str::trim).filter(|value| !value.is_empty())
}

fn property<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let (name, value) = line.trim_start_matches([' ', '\t', '*']).split_once(" = ")?;
        (name == key).then(|| value.trim().trim_matches('"')).filter(|value| !value.is_empty())
    })
}

fn pulse_sink(default: &str, sinks: &str) -> Option<Output> {
    let sink = sinks.split("\n\n").find(|s| field(s, "Name:") == Some(default))?;
    Some(output(default, field(sink, "Description:"), field(sink, "Active Port:"), sink, None))
}

fn pipewire_sink(node: &str, device: Option<&Value>) -> Option<Output> {
    let name = property(node, "node.name")?;
    let info = device.and_then(|dump| dump.get(0)?.get("info"));
    let port = info.and_then(|info| {
        let profile = property(node, "card.profile.device")?.parse::<u64>().ok()?;
        let route = info["params"]["Route"].as_array()?.iter().find(|r| {
            r["direction"] == "Output" && r["device"] == profile
        })?;
        route["name"].as_str()
    });
    let form = info.and_then(|info| info["props"]["device.form-factor"].as_str());
    Some(output(name, property(node, "node.description"), port, node, form))
}

fn output(
    sink: &str,
    description: Option<&str>,
    port: Option<&str>,
    properties: &str,
    card_form: Option<&str>,
) -> Output {
    // Neither the sink index nor the PipeWire device/profile number is stable.
    // The port matters even for unknown kinds: different jacks can share a sink.
    let id = match port {
        Some(port) => format!("linux:{sink}/{port}"),
        None => format!("linux:{sink}"),
    };
    let description = description.unwrap_or(sink);
    let route = port.and_then(named_kind);
    let named = named_kind(description);
    let form = card_form.or_else(|| property(properties, "device.form_factor"))
        .or_else(|| property(properties, "device.form-factor"))
        .and_then(named_kind);
    let kind = if named == Some(Kind::Car) || form == Some(Kind::Car) {
        Some(Kind::Car)
    } else {
        route.or(form).or(named)
            .or_else(|| property(properties, "device.icon_name").and_then(named_kind))
            .or_else(|| property(properties, "device.icon-name").and_then(named_kind))
    };
    let name = match kind {
        Some(Kind::Headphones) if named != kind => format!("Наушники · {description}"),
        Some(Kind::Speakers) if named != kind => format!("Колонки · {description}"),
        Some(Kind::Car) if named != kind => format!("Автомобиль · {description}"),
        _ => description.to_owned(),
    };
    Output { id, name, kind }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jack_change_on_one_sink_switches_profile_and_identity() {
        let default = "alsa_output.pci-0000_00_1f.3.analog-stereo";
        let sinks = "Sink #42\n\tName: hdmi\n\tDescription: HDMI\n\n\
            Sink #57\n\tName: alsa_output.pci-0000_00_1f.3.analog-stereo\n\
            \tDescription: Built-in Audio Analog Stereo\n\tProperties:\n\t\tdevice.form_factor = \"internal\"\n\
            \tPorts:\n\t\tanalog-output-speaker: Speakers (type: Speaker, priority: 10000)\n\
            \t\tanalog-output-headphones: Headphones (type: Headphones, priority: 9900)\n\
            \tActive Port: analog-output-speaker\n";
        let speakers = pulse_sink(default, sinks).unwrap();
        let plugged = sinks.replace("Port: analog-output-speaker", "Port: analog-output-headphones");
        let phones = pulse_sink(default, &plugged).unwrap();
        assert_eq!(speakers.kind, Some(Kind::Speakers));
        assert_eq!(phones.kind, Some(Kind::Headphones));
        assert_ne!(phones.id, speakers.id);
        assert_ne!(phones.name, speakers.name);
        assert_eq!(pulse_sink("unplugged", sinks), None);
    }

    #[test]
    fn bluetooth_metadata_beats_generic_profile_and_an_unknown_sink_remains_assignable() {
        let sink = "bluez_output.D4_6A_6A_42_7A_19.1";
        let list = format!("Sink #73\n\tName: {sink}\n\tDescription: BT-900\n\t\tdevice.form_factor = \"car\"\n\tActive Port: headset-output");
        assert_eq!(pulse_sink(sink, &list).unwrap().kind, Some(Kind::Car));
        let before = format!("Sink #31\n\tName: {sink}\n\tDescription: BT-900");
        let after = format!("Sink #87\n\tName: {sink}\n\tDescription: Новый приёмник");
        let unknown = pulse_sink(sink, &before).unwrap();
        assert_eq!(unknown.kind, None);
        assert_eq!(unknown.id, pulse_sink(sink, &after).unwrap().id);
    }

    #[test]
    fn wireplumber_alone_can_identify_a_device_without_a_card() {
        let node = "* node.name = \"virtual.usb\" \n* node.description = \"USB Headphones\"";
        let sink = pipewire_sink(node, None).unwrap();
        assert_eq!(sink.kind, Some(Kind::Headphones));
        assert_eq!(sink.name, "USB Headphones");
    }

    #[test]
    fn wireplumber_matches_only_the_output_route_for_the_active_node() {
        let node = r#"id 55, type PipeWire:Interface:Node
              card.profile.device = "1"
            * device.id = "43"
            * node.description = "Встроенное аудио"
            * node.name = "alsa_output.pci-0000_00_1f.3.HiFi__Speaker__sink""#;
        let device = serde_json::json!([{"id":43, "info":{"params":{"Route":[
            {"direction":"Input", "device":1, "name":"[In] Mic"},
            {"direction":"Output", "device":0, "name":"[Out] Speaker"},
            {"direction":"Output", "device":1, "name":"[Out] Headphones"}
        ]}}}]);
        let output = pipewire_sink(node, Some(&device)).unwrap();
        assert_eq!(output.kind, Some(Kind::Headphones));
        assert!(output.name.contains("Встроенное аудио"));
        assert!(output.id.ends_with("/[Out] Headphones"));
    }
}
