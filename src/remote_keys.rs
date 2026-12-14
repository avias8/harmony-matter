//! Sets up the remote's smart-home keys as buttons by itself (SPEC.md 3.6).
//!
//! When the bridge runs as a plugin on a hub with a remote that has smart-home keys (Harmony
//! Companion, Elite, Ultimate Home), it makes sure the hub has the plugin's "Matter buttons"
//! device and binds each key that is still free to that device's command, in every activity
//! and in Off. It only adds: a key the user bound to something else stays as it is.

use serde_json::{Map, Value, json};

use crate::hub::{HubClient, HubError};

/// The plugin's id (build/plugin/manifest.json).
pub const PLUGIN_ID: &str = "harmony-matter";

/// The smart-home keys, by the names the hub's key maps use, in button order: `Button1` is
/// the first. The printed labels follow. The remote numbers the 2x2 pad down each column,
/// lights (left) before plugs (right): `Ha2` is Light 2 and `Ha3` is Plug 1, as presses on
/// a Companion showed (2026-12-11).
pub const KEYS: [(&str, &str); 6] = [
    ("Ha1", "Light 1"),
    ("Ha2", "Light 2"),
    ("Ha3", "Plug 1"),
    ("Ha4", "Plug 2"),
    ("RockerUp", "Dimmer +"),
    ("RockerDown", "Dimmer -"),
];

/// Remote models (`/api/rf/status` `slots[].model`) that have the smart-home keys.
const MODELS_WITH_KEYS: [&str; 3] = ["companion", "elite", "ultimate_home"];

/// The key map entry that applies in every activity that does not bind the key, and in Off.
const ANY_ACTIVITY: &str = "-1";

/// The default button names: the keys' labels.
pub fn default_names() -> Vec<String> {
    KEYS.iter().map(|(_, label)| label.to_string()).collect()
}

/// Slots whose paired remote has the smart-home keys.
pub fn slots_with_keys(rf_status: &Value) -> Vec<u64> {
    let Some(slots) = rf_status.get("slots").and_then(Value::as_array) else {
        return Vec::new();
    };
    slots
        .iter()
        .filter(|s| s.get("active").and_then(Value::as_bool) == Some(true))
        .filter(|s| {
            s.get("model")
                .and_then(Value::as_str)
                .is_some_and(|m| MODELS_WITH_KEYS.contains(&m))
        })
        .filter_map(|s| s.get("slot").and_then(Value::as_u64))
        .collect()
}

/// The plugin's device in `GET /api/devices`, if there is one: its id and command names.
fn find_device(devices: &Value) -> Option<(String, Vec<String>)> {
    let list = devices.get("devices")?.as_array()?;
    let device = list
        .iter()
        .find(|d| d.get("plugin").and_then(Value::as_str) == Some(PLUGIN_ID))?;
    let id = match device.get("id").or_else(|| device.get("deviceId"))? {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let commands = device
        .get("commands")
        .and_then(Value::as_array)
        .map(|c| {
            c.iter()
                .filter_map(|c| c.get("name").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Some((id, commands))
}

// A remembered Bluetooth input can be asleep. Mere transport support, an
// incomplete pairing, or an unrelated Bluetooth controller isn't a handset.
fn paired_input(bt: &Value) -> bool {
    let bd = &bt["bd_remote"];
    if bd["pairing"] == true {
        return false;
    }
    let Some(addr) = bd["addr"].as_str() else {
        return false;
    };
    addr.len() == 17
        && addr != "00:00:00:00:00:00"
        && addr.split(':').count() == 6
        && addr
            .split(':')
            .all(|byte| byte.len() == 2 && byte.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn command(n: usize) -> Value {
    json!({ "name": format!("Button{n}"), "keyCode": format!("PLUGIN:{PLUGIN_ID}:Button{n}") })
}

/// Binds the first `count` keys to `Button1`... of the device in the map's `"-1"` entry,
/// where the key is free. Returns the keys it bound; `Err` when the map is left as it is
/// for a reason worth saying.
pub fn bind_keys(
    map: &mut Value,
    device_id: &str,
    count: usize,
) -> Result<Vec<&'static str>, String> {
    let root = map.as_object_mut().ok_or("the key map is not an object")?;
    if !root.contains_key("activities") {
        if root
            .keys()
            .any(|k| k != "remote" && k != "devices" && k != "layers")
        {
            // An old map with the activities at the top level (API.md 7.6): not edited.
            return Err("the key map has the old layout".to_string());
        }
        root.insert("activities".to_string(), Value::Object(Map::new()));
    }
    let activities = root
        .get_mut("activities")
        .and_then(Value::as_object_mut)
        .ok_or("the key map's activities are not an object")?;
    let has_fallback = activities.contains_key(ANY_ACTIVITY) || activities.contains_key("default");
    let filled = activities
        .iter()
        .filter(|(_, v)| v.as_object().is_some_and(|o| !o.is_empty()))
        .count();
    if !has_fallback && filled == 1 {
        // A key such a map does not bind uses its only activity's entry; a "-1" entry would
        // end that (API.md 7.6).
        return Err("the key map has one activity and no \"-1\" entry".to_string());
    }
    let entry = activities
        .entry(ANY_ACTIVITY)
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(entry) = entry.as_object_mut() else {
        return Err("the key map's \"-1\" entry is not an object".to_string());
    };
    let mut bound = Vec::new();
    for (n, (key, _)) in KEYS.iter().take(count).enumerate() {
        if entry.contains_key(*key) {
            continue;
        }
        entry.insert(
            key.to_string(),
            json!({
                "type": "command",
                "action": "device_cmd",
                "deviceId": device_id,
                "command": format!("Button{}", n + 1),
            }),
        );
        bound.push(*key);
    }
    Ok(bound)
}

/// Whether the hub has a remote with the smart-home keys; if so, makes sure the plugin's
/// device exists with the commands of `count` buttons and binds the free keys. **Changes the
/// hub's devices and key maps.**
pub async fn setup(hub: &HubClient, count: usize) -> Result<bool, HubError> {
    if count == 0 {
        return Ok(false);
    }
    let slots = slots_with_keys(&hub.get_value("/api/rf/status").await?);
    if slots.is_empty()
        && !hub
            .get_value("/api/bt-status")
            .await
            .as_ref()
            .is_ok_and(paired_input)
    {
        return Ok(false);
    }
    // Provision the bridge commands once. Only RF smart-home slots get
    // automatic bindings. The owner chooses every Bluetooth assignment.
    let count = count.min(crate::buttons::MAX_BUTTONS);
    let wanted: Vec<Value> = (1..=count).map(command).collect();
    let device_id = match find_device(&hub.get_value("/api/devices").await?) {
        Some((id, have)) => {
            let missing: Vec<Value> = wanted
                .iter()
                .filter(|c| !have.iter().any(|h| Some(h.as_str()) == c["name"].as_str()))
                .cloned()
                .collect();
            if !missing.is_empty() {
                // Append to the actual records, retaining custom labels, identifiers
                // and key codes. Refuse to overwrite a concurrently edited list.
                let current = hub.get_value("/api/devices").await?;
                if find_device(&current) != Some((id.clone(), have)) {
                    return Err(HubError::Protocol("Matter button device changed".into()));
                }
                let mut commands = current["devices"]
                    .as_array()
                    .and_then(|rows| rows.iter().find(|r| r["plugin"] == PLUGIN_ID))
                    .and_then(|d| d["commands"].as_array())
                    .cloned()
                    .ok_or_else(|| {
                        HubError::Protocol("Unreadable Matter button commands".into())
                    })?;
                commands.extend(missing);
                hub.post_value(
                    "/api/device-save",
                    &json!({ "deviceId": id, "commands": commands }),
                )
                .await?;
                log::info!("remote keys: added button commands to device {id}");
            }
            id
        }
        None => {
            let answer = hub
                .post_value(
                    "/api/device-save",
                    &json!({
                        "name": "Matter buttons",
                        "plugin": PLUGIN_ID,
                        "hideOnRemote": true,
                        "commands": wanted,
                    }),
                )
                .await?;
            let id = answer
                .get("deviceId")
                .and_then(Value::as_str)
                .ok_or_else(|| HubError::Protocol("device-save gave no deviceId".to_string()))?
                .to_string();
            log::info!("remote keys: created the \"Matter buttons\" device {id}");
            id
        }
    };
    for slot in slots {
        let path = format!("/api/rf-mapping?slot={slot}");
        let mut map = hub.get_value(&path).await?;
        match bind_keys(&mut map, &device_id, count) {
            Ok(bound) if bound.is_empty() => {}
            Ok(bound) => {
                hub.post_value(&format!("/api/rf-mapping-save?slot={slot}"), &map)
                    .await?;
                log::info!("remote keys: slot {slot}: bound {}", bound.join(", "));
            }
            Err(why) => log::warn!("remote keys: slot {slot} left as it is: {why}"),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_input_ignores_other_devices_and_placeholder_addresses() {
        let mut bt = json!({"remote":{"connected":true},"bd_remote":{"connected":false,"addr":"02:00:00:00:00:01"}});
        assert!(paired_input(&bt));
        bt["bd_remote"]["pairing"] = json!(true);
        assert!(!paired_input(&bt));
        for addr in [
            "",
            "None",
            "00:00:00:00:00:00",
            "01:02:03:04:05",
            "zz:00:00:00:00:00",
        ] {
            assert!(!paired_input(&json!({"bd_remote":{"addr":addr}})));
        }
        assert!(!paired_input(&json!({"remote":{"connected":true}})));
    }

    #[test]
    fn a_ps3_only_hub_gets_matter_commands_without_any_map_writes() {
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = HubClient::new("127.0.0.1", listener.local_addr().unwrap().port(), None);
        let server = std::thread::spawn(move || {
            for (route, reply) in [
                ("GET /api/rf/status", json!({"slots":[]})),
                (
                    "GET /api/bt-status",
                    json!({"running":true,"bd_remote":{"addr":"02:00:00:00:00:01"}}),
                ),
                ("GET /api/devices", json!({"devices":[]})),
                ("POST /api/device-save", json!({"ok":true,"deviceId":"7"})),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                let mut req = BufReader::new(&mut socket);
                let mut first = String::new();
                req.read_line(&mut first).unwrap();
                assert!(first.starts_with(route));
                let mut len = 0;
                for header in req.by_ref().lines() {
                    let h = header.unwrap().to_ascii_lowercase();
                    if h.is_empty() {
                        break;
                    }
                    if let Some(n) = h.strip_prefix("content-length:") {
                        len = n.trim().parse().unwrap()
                    }
                }
                if route.starts_with("POST") {
                    let mut buf = vec![0; len];
                    req.read_exact(&mut buf).unwrap();
                    let body: Value = serde_json::from_slice(&buf).unwrap();
                    assert_eq!(body["plugin"], PLUGIN_ID);
                    assert_eq!(body["hideOnRemote"], true);
                    assert_eq!(body["commands"], json!([command(1), command(2)]));
                }
                let body = reply.to_string();
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
            }
        });
        assert!(futures_lite::future::block_on(setup(&client, 2)).unwrap());
        server.join().unwrap();
    }
    #[test]
    fn finds_remotes_with_keys() {
        let status = json!({ "slots": [
            { "slot": 1, "model": "companion", "active": true },
            { "slot": 2, "model": "ultimate_one", "active": true },
            { "slot": 3, "model": "elite", "active": false },
            { "slot": 4, "model": "ultimate_home", "active": true },
        ]});
        assert_eq!(slots_with_keys(&status), [1, 4]);
        assert!(slots_with_keys(&json!({})).is_empty());
    }

    #[test]
    fn finds_the_plugin_device() {
        let devices = json!({ "devices": [
            { "id": "1", "name": "TV" },
            { "id": "7", "plugin": "harmony-matter", "commands": [{ "name": "Button1" }] },
        ]});
        assert_eq!(
            find_device(&devices),
            Some(("7".into(), vec!["Button1".into()]))
        );
        assert_eq!(find_device(&json!({ "devices": [] })), None);
    }

    #[test]
    fn binds_only_free_keys_in_the_any_activity_entry() {
        let mut map = json!({
            "activities": {
                "1": { "Menu": {} },
                "2": { "Menu": {} },
                "-1": { "Ha2": { "action": "activity_start", "activityId": "1" } },
            },
            "remote": "Harmony Companion",
        });
        let bound = bind_keys(&mut map, "9", 6).unwrap();
        assert_eq!(bound, ["Ha1", "Ha3", "Ha4", "RockerUp", "RockerDown"]);
        let any = &map["activities"]["-1"];
        assert_eq!(any["Ha2"]["action"], "activity_start"); // the user's own binding stays
        assert_eq!(any["Ha1"]["command"], "Button1");
        assert_eq!(any["Ha3"]["command"], "Button3");
        assert_eq!(any["RockerDown"]["command"], "Button6");
        assert_eq!(any["Ha1"]["deviceId"], "9");
        assert_eq!(map["remote"], "Harmony Companion");
        // A second run changes nothing.
        assert!(bind_keys(&mut map, "9", 6).unwrap().is_empty());
    }

    #[test]
    fn names_the_buttons_by_the_printed_labels() {
        // The pad is numbered down each column: Ha2 is the second light, Ha3 the first plug.
        assert_eq!(
            default_names(),
            [
                "Light 1", "Light 2", "Plug 1", "Plug 2", "Dimmer +", "Dimmer -"
            ]
        );
    }

    #[test]
    fn binds_as_many_keys_as_buttons() {
        let mut map = json!({});
        assert_eq!(bind_keys(&mut map, "9", 2).unwrap(), ["Ha1", "Ha2"]);
    }

    #[test]
    fn leaves_maps_it_would_change_the_meaning_of() {
        let mut one = json!({ "activities": { "1": { "Menu": {} } } });
        assert!(bind_keys(&mut one, "9", 6).is_err());
        let mut old = json!({ "1": { "Menu": {} } });
        assert!(bind_keys(&mut old, "9", 6).is_err());
        assert_eq!(old, json!({ "1": { "Menu": {} } }));
    }
}
