//! Which Matter endpoint belongs to which activity, kept on disk.
//!
//! Home apps remember names, rooms and automations per endpoint number, so an activity keeps
//! its number for good: across restarts, renames, and being removed and added again. Numbers
//! are never reused. The file also remembers each hub's activity list, so the bridge can
//! start while a hub is unreachable.

use std::io;
use std::path::Path;

use crate::hub::Activity;

const FILE_NAME: &str = "endpoints";

/// Endpoints 0 and 1 are the root and the Aggregator. Bridged endpoints start well above
/// the numbers the earlier fake bridge used (2 to 4), so a Home app never mixes them up.
pub const FIRST_ENDPOINT: u16 = 10;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub endpoint: u16,
    /// The hub's factory unit id (`hub_id` of `/api/status`).
    pub hub_id: String,
    pub activity_id: String,
    /// Whether the hub had this activity when it was last read.
    pub present: bool,
    pub name: String,
}

#[derive(Debug, Default, PartialEq)]
pub struct Registry {
    /// `(host, hub_id)`: which hub was found at a configured host.
    hubs: Vec<(String, String)>,
    entries: Vec<Entry>,
}

/// Tabs and line breaks separate fields and records.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

impl Registry {
    pub fn parse(text: &str) -> Self {
        let mut this = Self::default();
        for line in text.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            match fields.as_slice() {
                ["H", host, hub_id] => this.hubs.push((host.to_string(), hub_id.to_string())),
                ["E", endpoint, hub_id, activity_id, present, name] => {
                    if let Ok(endpoint) = endpoint.parse() {
                        this.entries.push(Entry {
                            endpoint,
                            hub_id: hub_id.to_string(),
                            activity_id: activity_id.to_string(),
                            present: *present == "1",
                            name: name.to_string(),
                        });
                    }
                }
                _ => {}
            }
        }
        this
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for (host, hub_id) in &self.hubs {
            out.push_str(&format!("H\t{host}\t{hub_id}\n"));
        }
        for e in &self.entries {
            out.push_str(&format!(
                "E\t{}\t{}\t{}\t{}\t{}\n",
                e.endpoint,
                e.hub_id,
                e.activity_id,
                u8::from(e.present),
                e.name
            ));
        }
        out
    }

    pub fn load(state_dir: &Path) -> io::Result<Self> {
        match std::fs::read_to_string(state_dir.join(FILE_NAME)) {
            Ok(text) => Ok(Self::parse(&text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save(&self, state_dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(state_dir)?;
        // Write beside the file and rename, so a crash never leaves half a registry.
        let tmp = state_dir.join(format!("{FILE_NAME}.tmp"));
        std::fs::write(&tmp, self.to_text())?;
        std::fs::rename(tmp, state_dir.join(FILE_NAME))
    }

    /// The hub last seen at this host, if any.
    pub fn hub_id_at(&self, host: &str) -> Option<&str> {
        self.hubs
            .iter()
            .find(|(h, _)| h == host)
            .map(|(_, id)| id.as_str())
    }

    /// Records the activity list just read from the hub at `host`. New activities get the
    /// next free endpoint number; missing ones are kept but marked absent.
    pub fn update(&mut self, host: &str, hub_id: &str, activities: &[Activity]) {
        let hub_id = clean(hub_id);
        self.hubs.retain(|(h, _)| h != host);
        self.hubs.push((host.to_string(), hub_id.clone()));
        for e in self.entries.iter_mut().filter(|e| e.hub_id == hub_id) {
            e.present = false;
        }
        for activity in activities {
            let activity_id = clean(&activity.id);
            let name = clean(&activity.name);
            let existing = self
                .entries
                .iter_mut()
                .find(|e| e.hub_id == hub_id && e.activity_id == activity_id);
            match existing {
                Some(e) => {
                    e.present = true;
                    e.name = name;
                }
                None => {
                    let endpoint = self
                        .entries
                        .iter()
                        .map(|e| e.endpoint + 1)
                        .max()
                        .unwrap_or(FIRST_ENDPOINT)
                        .max(FIRST_ENDPOINT);
                    self.entries.push(Entry {
                        endpoint,
                        hub_id: hub_id.clone(),
                        activity_id,
                        present: true,
                        name,
                    });
                }
            }
        }
    }

    /// The activities a hub has, in the order they were first seen.
    pub fn present(&self, hub_id: &str) -> impl Iterator<Item = &Entry> {
        self.entries
            .iter()
            .filter(move |e| e.present && e.hub_id == hub_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn activity(id: &str, name: &str) -> Activity {
        Activity {
            id: id.into(),
            name: name.into(),
        }
    }

    fn endpoints(r: &Registry, hub: &str) -> Vec<(u16, String)> {
        r.present(hub)
            .map(|e| (e.endpoint, e.name.clone()))
            .collect()
    }

    #[test]
    fn numbers_are_assigned_once_and_never_reused() {
        let mut r = Registry::default();
        r.update(
            "10.0.0.1",
            "hubA",
            &[activity("2", "Watch TV"), activity("5", "Play Xbox")],
        );
        r.update("10.0.0.2", "hubB", &[activity("2", "Watch TV")]);
        assert_eq!(
            endpoints(&r, "hubA"),
            [(10, "Watch TV".into()), (11, "Play Xbox".into())]
        );
        assert_eq!(endpoints(&r, "hubB"), [(12, "Watch TV".into())]);

        // Activity 2 is removed and one is added: the new one gets a new number.
        r.update(
            "10.0.0.1",
            "hubA",
            &[activity("5", "Play Xbox"), activity("9", "Music")],
        );
        assert_eq!(
            endpoints(&r, "hubA"),
            [(11, "Play Xbox".into()), (13, "Music".into())]
        );

        // Activity 2 comes back, renamed: it has its old number again.
        r.update(
            "10.0.0.1",
            "hubA",
            &[activity("2", "Watch Telly"), activity("5", "Play Xbox")],
        );
        assert_eq!(
            endpoints(&r, "hubA"),
            [(10, "Watch Telly".into()), (11, "Play Xbox".into())]
        );
    }

    #[test]
    fn follows_a_hub_to_a_new_address() {
        let mut r = Registry::default();
        r.update("10.0.0.1", "hubA", &[activity("2", "Watch TV")]);
        r.update("10.0.0.7", "hubA", &[activity("2", "Watch TV")]);
        assert_eq!(r.hub_id_at("10.0.0.7"), Some("hubA"));
        assert_eq!(endpoints(&r, "hubA"), [(10, "Watch TV".into())]);
    }

    #[test]
    fn text_roundtrip_and_strange_names() {
        let mut r = Registry::default();
        r.update(
            "10.0.0.1",
            "hubA",
            &[
                activity("2", "Tab\there\nline"),
                activity("3", "SAT/CAT TV"),
            ],
        );
        let text = r.to_text();
        assert_eq!(text.lines().count(), 3);
        assert_eq!(Registry::parse(&text), r);
        assert_eq!(endpoints(&r, "hubA")[0].1, "Tab here line");
        assert_eq!(Registry::parse("garbage\nE\tx\ty\n"), Registry::default());
    }

    #[test]
    fn saves_and_loads() {
        let dir =
            std::env::temp_dir().join(format!("harmony-matter-registry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(Registry::load(&dir).unwrap(), Registry::default());
        let mut r = Registry::default();
        r.update("10.0.0.1", "hubA", &[activity("2", "Watch TV")]);
        r.save(&dir).unwrap();
        assert_eq!(Registry::load(&dir).unwrap(), r);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
