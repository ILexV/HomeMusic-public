use super::{named_kind, Inventory, Kind, Output, Route};
use serde_json::Value;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(super) fn detect() -> Option<Inventory> {
    // Includes pipewire-pulse. Use the C locale so older pactl versions that
    // predate JSON and get-default-sink can be queried the same way.
    let deadline = Instant::now() + Duration::from_millis(500);
    let pulse = || {
        let info = command("pactl", &["info"], deadline)?;
        let sinks = command("pactl", &["list", "sinks"], deadline)?;
        Some(pulse_sinks(field(&info, "Default Sink:"), &sinks))
    };
    pulse().or_else(|| {
        let deadline = Instant::now() + Duration::from_millis(500);
        let node = command("wpctl", &["inspect", "@DEFAULT_AUDIO_SINK@"], deadline);
        let default = node.as_deref().and_then(|n| property(n, "node.name"));
        let dump = command("pw-dump", &[], deadline)?;
        let dump: Value = serde_json::from_str(&dump).ok()?;
        Some(pipewire_sinks(default, dump.as_array()?))
    })
}

// A port can change without a new sink or a new default. Wake the worker on
// server/card/sink events instead of relying only on the periodic safety poll.
pub(crate) struct Subscription {
    child: std::process::Child,
    reader: UnixStream,
    partial: String,
}

impl Subscription {
    pub fn open() -> Option<Self> {
        let (reader, writer) = UnixStream::pair().ok()?;
        reader.set_nonblocking(true).ok()?;
        let child = Command::new("pactl").arg("subscribe").env("LC_ALL", "C.UTF-8")
            .stdin(Stdio::null()).stdout(OwnedFd::from(writer)).stderr(Stdio::null()).spawn().ok()?;
        Some(Self { child, reader, partial: String::new() })
    }

    pub fn changed(&mut self, active: Option<u32>) -> Option<(bool, bool)> {
        let mut buf = [0; 4096];
        let mut changed = false;
        let mut removed = false;
        for _ in 0..4 {
            match self.reader.read(&mut buf) {
                Ok(0) => return None,
                Ok(n) => {
                    self.partial.push_str(std::str::from_utf8(&buf[..n]).ok()?);
                    if let Some(end) = self.partial.rfind('\n') {
                        for line in self.partial[..end].lines() {
                            changed |= line.contains(" on sink ") || line.contains(" on server ") || line.contains(" on card ");
                            removed |= removed_active_sink(line, active);
                        }
                        self.partial.drain(..=end);
                    }
                    if self.partial.len() > 4096 { return None; }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => return None,
            }
        }
        Some((changed, removed))
    }
}

fn removed_active_sink(line: &str, active: Option<u32>) -> bool {
    active.is_some_and(|id| line.strip_prefix("Event 'remove' on sink #")
        .and_then(|v| v.trim().parse::<u32>().ok()) == Some(id))
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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
            if data.len() + n > 4 * 1024 * 1024 { return None; }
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

fn pulse_sinks(default: Option<&str>, sinks: &str) -> Inventory {
    let mut inventory = Inventory::default();
    for sink in sinks.split("\n\n").take(256) {
        let Some(name) = field(sink, "Name:") else { continue };
        let output = output(name, field(sink, "Description:"), field(sink, "Active Port:"), sink, None);
        if default == Some(name) { inventory.default = Some(output.id.clone()); }
        let pulse_index = field(sink, "Sink #").and_then(|index| index.parse().ok());
        inventory.routes.push(Route { output, device: format!("pulse/{name}"), pulse_index });
    }
    inventory
}

fn pipewire_sinks(default: Option<&str>, dump: &[Value]) -> Inventory {
    let mut inventory = Inventory::default();
    for item in dump.iter().filter(|v| v["info"]["props"]["media.class"] == "Audio/Sink").take(256) {
        let props = &item["info"]["props"];
        let Some(name) = props["node.name"].as_str().filter(|n| !n.is_empty() && !n.contains('\0')) else { continue };
        // PipeWire can encode profile and parent IDs as either strings or integers.
        let number = |v: &Value| v.as_u64().or_else(|| v.as_str()?.parse().ok());
        let info = number(&props["device.id"]).and_then(|id| dump.iter().find(|d| d["id"] == id)).map(|d| &d["info"]);
        let port = info.and_then(|info| {
            let profile = number(&props["card.profile.device"])?;
            let route = info["params"]["Route"].as_array()?.iter().find(|r| {
                r["direction"] == "Output" && r["device"] == profile
            })?;
            route["name"].as_str()
        });
        let form = info.and_then(|info| info["props"]["device.form-factor"].as_str())
            .or_else(|| props["device.form-factor"].as_str()).or_else(|| props["device.icon-name"].as_str());
        let output = output(name, props["node.description"].as_str(), port, "", form);
        if default == Some(name) { inventory.default = Some(output.id.clone()); }
        inventory.routes.push(Route { output, device: format!("pipewire/{name}"), pulse_index: None });
    }
    inventory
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

    fn pulse_sink(default: &str, sinks: &str) -> Option<Output> {
        let inventory = pulse_sinks(Some(default), sinks);
        inventory.find(None).map(|route| route.output.clone())
    }

    #[test]
    fn only_removing_the_selected_sink_trips_the_early_gate() {
        let inventory = pulse_sinks(Some("desk"), "Sink #3\n\tName: desk\n\nSink #31\n\tName: headset");
        let active = inventory.find(Some("linux:headset")).unwrap().pulse_index;
        assert_eq!(inventory.find(None).unwrap().device, "pulse/desk");
        assert!(inventory.find(Some("linux:unplugged")).is_none());
        assert!(removed_active_sink("Event 'remove' on sink #31", active));
        assert!(!removed_active_sink("Event 'remove' on sink #3", active));
        assert!(!removed_active_sink("Event 'remove' on sink-input #31", active));
        assert!(!removed_active_sink("Event 'change' on sink #31", active));
    }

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
        let after = pulse_sinks(Some(default), &plugged);
        assert!(after.find(Some(&speakers.id)).is_none());
        assert_eq!(after.find(None).unwrap().device, format!("pulse/{default}"));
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
        let node = serde_json::json!({"info":{"props":{"media.class":"Audio/Sink",
            "node.name":"virtual.usb", "node.description":"USB Headphones"}}});
        let inventory = pipewire_sinks(None, &[node]);
        assert!(inventory.find(None).is_none());
        let sink = inventory.find(Some("linux:virtual.usb")).unwrap();
        assert_eq!(sink.output.kind, Some(Kind::Headphones));
        assert_eq!(sink.device, "pipewire/virtual.usb");
    }

    #[test]
    fn wireplumber_matches_only_the_output_route_for_the_active_node() {
        let node = serde_json::json!({"id":55,"info":{"props":{"media.class":"Audio/Sink",
            "card.profile.device":"1", "device.id":43, "node.description":"Встроенное аудио",
            "node.name":"alsa_output.pci"}}});
        let device = serde_json::json!({"id":43, "info":{"params":{"Route":[
            {"direction":"Input", "device":1, "name":"[In] Mic"},
            {"direction":"Output", "device":0, "name":"[Out] Speaker"},
            {"direction":"Output", "device":1, "name":"[Out] Headphones"}
        ]}}});
        let inventory = pipewire_sinks(Some("alsa_output.pci"), &[node, device]);
        let output = &inventory.find(None).unwrap().output;
        assert_eq!(output.kind, Some(Kind::Headphones));
        assert!(output.name.contains("Встроенное аудио"));
        assert!(output.id.ends_with("/[Out] Headphones"));
    }
}
