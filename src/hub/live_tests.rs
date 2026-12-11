//! Read-only tests against real hubs. They are ignored by default; run them with
//!
//! ```text
//! $env:HARMONY_LIVE_HOSTS = "10.0.0.245,10.0.0.121"; cargo test live -- --ignored --nocapture
//! ```
//!
//! Tokens come from Windows Credential Manager (`harmony-ng/<host>`) or `HARMONY_TOKEN`.
//! Nothing here starts an activity or powers a hub off.

use futures_lite::future::block_on;

use super::{DEFAULT_PORT, HubClient, HubEvent};
use crate::secrets;

fn clients() -> Vec<HubClient> {
    let hosts = std::env::var("HARMONY_LIVE_HOSTS")
        .expect("set HARMONY_LIVE_HOSTS to a comma-separated host list");
    hosts
        .split(',')
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(|host| {
            let token = secrets::load(&secrets::default_source(host)).expect("hub token");
            HubClient::new(host, DEFAULT_PORT, Some(token))
        })
        .collect()
}

#[test]
#[ignore = "talks to real hubs (read-only)"]
fn live_rest_and_ws_agree() {
    for hub in clients() {
        block_on(async {
            let status = hub.status().await.unwrap();
            assert_eq!(status.api_version, 2, "{}", hub.host());
            let activities = hub.activities().await.unwrap();
            assert!(!activities.is_empty(), "{}", hub.host());
            let rest = hub.current_activity().await.unwrap();
            if let Some(id) = rest.current() {
                assert!(activities.iter().any(|a| a.id == id));
            }
            let mut events = hub.events().await.unwrap();
            let first = events.next().await.unwrap();
            let Some(HubEvent::Snapshot {
                activity_state: Some(ws),
            }) = first
            else {
                panic!(
                    "first event of {} is not a snapshot with a state",
                    hub.host()
                );
            };
            assert_eq!(ws.activity, rest.activity, "{}", hub.host());
            println!(
                "{}: {} activities, current {:?}",
                status.hub_name,
                activities.len(),
                rest.current()
            );
        });
    }
}

#[test]
#[ignore = "talks to real hubs (read-only)"]
fn live_wrong_token_is_refused() {
    for hub in clients() {
        let bad = HubClient::new(
            hub.host(),
            DEFAULT_PORT,
            Some(secrets::Token::new("pat_00000000000000000000000000000000").unwrap()),
        );
        let rest = block_on(bad.current_activity()).err().unwrap();
        assert!(
            matches!(rest, super::HubError::Api { status: 401, .. }),
            "{rest}"
        );
        let ws = block_on(bad.events()).err().unwrap();
        assert!(
            matches!(ws, super::HubError::Api { status: 401, .. }),
            "{ws}"
        );
    }
}
