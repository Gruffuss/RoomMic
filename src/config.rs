// Persistent settings stored next to the executable as key=value lines:
// mic, speaker, output (device ids), self_id, partner_id, partner_name,
// auto_volume (1 or 0), noise (0-5: off, low, moderate, high, very high, RNNoise).
// Each save rewrites only its own keys and keeps the rest.

use std::collections::BTreeMap;
use std::path::PathBuf;

pub const FILE_NAME: &str = "roommic.cfg";

pub struct Config {
    pub mic: Option<String>,
    pub speaker: Option<String>,
    pub output: Option<String>,
    /// This copy's id on the partner link, made at first run.
    pub self_id: Option<u64>,
    /// COMPUTERNAME of the PC that made self_id.
    pub self_host: Option<String>,
    pub partner_id: Option<u64>,
    pub partner_name: Option<String>,
    pub auto_volume: bool,
    /// Noise suppression level, an index into aec::NOISE_LEVELS.
    pub noise: u8,
}

fn config_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join(FILE_NAME))
}

fn parse(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

/// Applies `updates` (None removes the key) to the file's text, keeping
/// every other key.
fn merge(text: &str, updates: &[(&str, Option<String>)]) -> String {
    let mut map = parse(text);
    for (k, v) in updates {
        match v {
            Some(v) => map.insert(k.to_string(), v.clone()),
            None => map.remove(*k),
        };
    }
    map.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("\n")
}

fn read() -> String {
    config_path().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default()
}

fn write(updates: &[(&str, Option<String>)]) {
    let Some(path) = config_path() else { return };
    write_at(&path, updates);
}

fn write_at(path: &std::path::Path, updates: &[(&str, Option<String>)]) {
    // The engine and the partner-events thread both save: one at a time,
    // or one's read-merge-write can drop the other's keys.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let _ = std::fs::write(path, merge(&text, updates));
}

impl Config {
    /// self_id, unless it was made on another PC (a copied roommic.cfg).
    pub fn own_id(&self, host: &str) -> Option<u64> {
        self.self_id.filter(|_| self.self_host.as_deref() == Some(host))
    }
}

pub fn load() -> Config {
    let map = parse(&read());
    let id = |k: &str| map.get(k).and_then(|v| v.parse().ok());
    Config {
        mic: map.get("mic").cloned(),
        speaker: map.get("speaker").cloned(),
        output: map.get("output").cloned(),
        self_id: id("self_id"),
        self_host: map.get("self_host").cloned(),
        partner_id: id("partner_id"),
        partner_name: map.get("partner_name").cloned(),
        auto_volume: map.get("auto_volume").is_some_and(|v| v == "1"),
        noise: map.get("noise").and_then(|v| v.parse().ok()).filter(|&n: &u8| (n as usize) < crate::aec::NOISE_LEVELS.len()).unwrap_or(crate::aec::DEFAULT_NOISE),
    }
}

pub fn save(mic: Option<&str>, speaker: Option<&str>, output: Option<&str>) {
    write(&[
        ("mic", mic.map(str::to_string)),
        ("speaker", speaker.map(str::to_string)),
        ("output", output.map(str::to_string)),
    ]);
}

pub fn save_auto_volume(on: bool) {
    write(&[("auto_volume", Some(if on { "1" } else { "0" }.into()))]);
}

pub fn save_noise(level: u8) {
    write(&[("noise", Some(level.to_string()))]);
}

/// This PC's name, as shown to the partner and kept with self_id.
pub fn host_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "RoomMic".into())
}

pub fn save_partner(self_id: u64, partner: Option<(u64, &str)>) {
    write(&[
        ("self_id", Some(self_id.to_string())),
        ("self_host", Some(host_name())),
        ("partner_id", partner.map(|(id, _)| id.to_string())),
        ("partner_name", partner.map(|(_, n)| n.to_string())),
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_config_gets_new_id() {
        let mut c = Config { mic: None, speaker: None, output: None, self_id: Some(7), self_host: Some("PC-A".into()), partner_id: None, partner_name: None, auto_volume: false, noise: 2 };
        assert_eq!(c.own_id("PC-A"), Some(7));
        assert_eq!(c.own_id("PC-B"), None, "an id made on another PC was reused");
        c.self_host = None;
        assert_eq!(c.own_id("PC-A"), None);
    }

    #[test]
    fn concurrent_writes_keep_both() {
        let path = std::env::temp_dir().join(format!("raec-cfg-{}.cfg", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::thread::scope(|s| {
            for key in ["a", "b"] {
                let path = &path;
                s.spawn(move || {
                    for i in 0..300 {
                        write_at(path, &[(key, Some(i.to_string()))]);
                    }
                });
            }
        });
        let m = parse(&std::fs::read_to_string(&path).unwrap_or_default());
        std::fs::remove_file(&path).ok();
        assert_eq!((m.get("a").map(String::as_str), m.get("b").map(String::as_str)), (Some("299"), Some("299")));
    }

    #[test]
    fn merge_keeps_other_keys() {
        let text = "mic=m1\nspeaker=s1\noutput=usbip\nself_id=7\npartner_id=9\npartner_name=ANA";
        let devices = merge(text, &[("mic", Some("m2".into())), ("speaker", None), ("output", Some("usbip".into()))]);
        let m = parse(&devices);
        assert_eq!(m.get("mic").map(String::as_str), Some("m2"));
        assert_eq!(m.get("speaker"), None);
        assert_eq!(m.get("partner_id").map(String::as_str), Some("9"));
        let unpaired = merge(&devices, &[("partner_id", None), ("partner_name", None)]);
        let m = parse(&unpaired);
        assert_eq!(m.get("mic").map(String::as_str), Some("m2"));
        assert_eq!(m.get("self_id").map(String::as_str), Some("7"));
        assert_eq!(m.get("partner_id"), None);
    }
}
