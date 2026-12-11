//! Client for one Harmony-NG hub: REST on port 8089 and the `/ws` event stream.
//!
//! Routes and message shapes follow Harmony-NG `docs/API.md` (sections 1.2, 4.1 to 4.4,
//! 10 and 11). Nothing here guesses a route.

mod http;
#[cfg(test)]
mod live_tests;
#[cfg(test)]
pub(crate) mod testutil;
mod ws;

use std::fmt;
use std::future::Future;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use async_io::{Async, Timer};
use futures_lite::io::{AsyncRead, AsyncWrite};
use serde::Deserialize;

use crate::secrets::Token;

pub const DEFAULT_PORT: u16 = 8089;

/// Time allowed for connecting and for one REST exchange.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The hub pings a silent client every 30 s (API.md 10.15), so a connection on which no
/// frame at all (ping or message) arrives for this long is dead.
const EVENT_SILENCE_TIMEOUT: Duration = Duration::from_secs(75);

#[derive(Debug)]
pub enum HubError {
    Io(std::io::Error),
    Timeout,
    /// The hub answered with an error status. `message` is its `error` text, never a secret.
    Api {
        status: u16,
        message: String,
    },
    /// The hub sent something this client does not understand.
    Protocol(String),
}

impl fmt::Display for HubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HubError::Io(e) => write!(f, "network error: {e}"),
            HubError::Timeout => write!(f, "timed out"),
            HubError::Api { status, message } => write!(f, "hub answered {status}: {message}"),
            HubError::Protocol(msg) => write!(f, "unexpected answer: {msg}"),
        }
    }
}

impl std::error::Error for HubError {}

impl From<std::io::Error> for HubError {
    fn from(e: std::io::Error) -> Self {
        HubError::Io(e)
    }
}

impl From<serde_json::Error> for HubError {
    fn from(e: serde_json::Error) -> Self {
        HubError::Protocol(format!("bad JSON: {e}"))
    }
}

/// `GET /api/status` (API.md 1.2), the fields this program uses.
#[derive(Debug, Clone, Deserialize)]
pub struct HubStatus {
    pub hub_name: String,
    /// Factory unit id: unique per hub and stable across reflashes.
    pub hub_id: String,
    pub version: String,
    pub api_version: u32,
    #[serde(default)]
    pub auth_enabled: bool,
    /// The caller's own role, `admin` or `user`.
    #[serde(default)]
    pub role: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Activity {
    pub id: String,
    pub name: String,
}

/// `GET /api/activities` (API.md 4.1). The list is in the hub's display order.
#[derive(Debug, Clone, Deserialize)]
pub struct ActivityList {
    pub activities: Vec<Activity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(from = "u8")]
pub enum RunState {
    Idle,
    Starting,
    Running,
    Stopping,
    Unknown(u8),
}

impl From<u8> for RunState {
    fn from(n: u8) -> Self {
        match n {
            0 => RunState::Idle,
            1 => RunState::Starting,
            2 => RunState::Running,
            3 => RunState::Stopping,
            n => RunState::Unknown(n),
        }
    }
}

/// The hub's "no activity" id.
const NO_ACTIVITY: &str = "-1";

/// `GET /api/current_activity` (API.md 4.2), the `get_state` reply and the pushed
/// `activity_state` event (10.8): all three have this shape.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ActivityState {
    /// Current activity id, `"-1"` when idle. While `Starting` it is still the previous one.
    pub activity: String,
    pub state: RunState,
    #[serde(default)]
    pub busy: bool,
    /// Request waiting behind the running transition: an activity id, or `"-1"` for power off.
    #[serde(default)]
    pub queued: Option<String>,
    #[serde(default)]
    pub sending: bool,
}

impl ActivityState {
    /// The activity the hub is in, `None` when it is off.
    pub fn current(&self) -> Option<&str> {
        (self.activity != NO_ACTIVITY).then_some(self.activity.as_str())
    }
}

/// What the hub did with a start or power-off request (API.md 4.3, 4.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Accepted {
    Starting,
    Stopping,
    /// Another transition runs; the hub runs this request after it.
    Queued,
    Other(String),
}

/// A message pushed on `/ws` (API.md 10.8 to 10.14).
#[derive(Debug, Clone, PartialEq)]
pub enum HubEvent {
    /// First frame after connecting: the state at that moment. Nothing older is replayed.
    Snapshot {
        activity_state: Option<ActivityState>,
    },
    ActivityState(ActivityState),
    /// Configuration files were written: `devices`, `activities`, `settings`, `remote_map`.
    /// It does not mean the content differs; re-read what you cache.
    ConfigChanged {
        files: Vec<String>,
    },
    /// One step of a running switch (API.md 10.9). `activity` is the switch's target,
    /// `"-1"` for a power off.
    ActivityProgress {
        activity: String,
        state: RunState,
    },
    /// Any other message type; carries the type only.
    Other(String),
}

impl HubEvent {
    pub fn parse(text: &str) -> Result<Self, HubError> {
        let mut value: serde_json::Value = serde_json::from_str(text)?;
        let kind = value
            .get("type")
            .and_then(|t| t.as_str())
            .ok_or_else(|| HubError::Protocol("event without a type".to_string()))?
            .to_string();
        Ok(match kind.as_str() {
            "snapshot" => {
                let state = value.get_mut("activity_state").map(serde_json::Value::take);
                HubEvent::Snapshot {
                    activity_state: match state {
                        None | Some(serde_json::Value::Null) => None,
                        Some(v) => Some(serde_json::from_value(v)?),
                    },
                }
            }
            "activity_state" => HubEvent::ActivityState(serde_json::from_value(value)?),
            "config_changed" => {
                #[derive(Deserialize)]
                struct ConfigChanged {
                    #[serde(default)]
                    files: Vec<String>,
                }
                let c: ConfigChanged = serde_json::from_value(value)?;
                HubEvent::ConfigChanged { files: c.files }
            }
            "activity_progress" => {
                #[derive(Deserialize)]
                struct Progress {
                    activity: String,
                    #[serde(rename = "stateCode")]
                    state_code: u8,
                }
                let p: Progress = serde_json::from_value(value)?;
                HubEvent::ActivityProgress {
                    activity: p.activity,
                    state: p.state_code.into(),
                }
            }
            _ => HubEvent::Other(kind),
        })
    }
}

async fn with_timeout<T>(
    limit: Duration,
    work: impl Future<Output = Result<T, HubError>>,
) -> Result<T, HubError> {
    futures_lite::future::or(work, async {
        Timer::after(limit).await;
        Err(HubError::Timeout)
    })
    .await
}

/// One REST exchange on an open connection, answer parsed as JSON.
async fn call<S, T>(
    stream: &mut S,
    host: &str,
    bearer: Option<&str>,
    method: &str,
    path: &str,
    json_body: Option<&str>,
) -> Result<T, HubError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    T: serde::de::DeserializeOwned,
{
    let request = http::Request {
        method,
        host,
        path,
        bearer,
        json_body,
    };
    let response = http::roundtrip(stream, &request).await?;
    if response.status != 200 {
        // Errors look like {"ok": false, "error": "..."} (API.md 4.3).
        #[derive(Deserialize)]
        struct ApiError {
            error: String,
        }
        let message = serde_json::from_slice::<ApiError>(&response.body)
            .map(|e| e.error)
            .unwrap_or_default();
        return Err(HubError::Api {
            status: response.status,
            message,
        });
    }
    Ok(serde_json::from_slice(&response.body)?)
}

fn accepted(answer: TransitionAnswer) -> Result<Accepted, HubError> {
    if !answer.success {
        return Err(HubError::Protocol(
            "hub answered 200 without success".to_string(),
        ));
    }
    Ok(match answer.state.as_str() {
        "starting" => Accepted::Starting,
        "stopping" => Accepted::Stopping,
        "queued" => Accepted::Queued,
        other => Accepted::Other(other.to_string()),
    })
}

#[derive(Deserialize)]
struct TransitionAnswer {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    state: String,
}

async fn start_activity_on<S>(
    stream: &mut S,
    host: &str,
    bearer: Option<&str>,
    activity_id: &str,
) -> Result<Accepted, HubError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let body = serde_json::json!({ "activity": activity_id }).to_string();
    accepted(call(stream, host, bearer, "POST", "/api/activity", Some(&body)).await?)
}

async fn power_off_on<S>(
    stream: &mut S,
    host: &str,
    bearer: Option<&str>,
) -> Result<Accepted, HubError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    accepted(call(stream, host, bearer, "POST", "/api/poweroff", Some("{}")).await?)
}

/// A hub's address and credentials. Cheap to clone; holds no connection.
#[derive(Debug, Clone)]
pub struct HubClient {
    host: String,
    port: u16,
    token: Option<Token>,
}

impl HubClient {
    /// `token` is `None` only where the hub needs none: authentication off, or the caller
    /// runs on the hub itself (requests from 127.0.0.1 are always admin, API.md 11).
    pub fn new(host: impl Into<String>, port: u16, token: Option<Token>) -> Self {
        Self {
            host: host.into(),
            port,
            token,
        }
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    fn host_header(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    fn bearer(&self) -> Option<&str> {
        self.token.as_ref().map(Token::expose)
    }

    async fn connect(&self) -> Result<Async<TcpStream>, HubError> {
        // Hub hosts are IP literals or LAN names; resolving them here is quick.
        let addr = (self.host.as_str(), self.port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| HubError::Protocol("host has no address".to_string()))?;
        Ok(Async::<TcpStream>::connect(addr).await?)
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, HubError> {
        with_timeout(REQUEST_TIMEOUT, async {
            let mut stream = self.connect().await?;
            call(
                &mut stream,
                &self.host_header(),
                self.bearer(),
                "GET",
                path,
                None,
            )
            .await
        })
        .await
    }

    /// A GET whose answer is any JSON.
    pub async fn get_value(&self, path: &str) -> Result<serde_json::Value, HubError> {
        self.get(path).await
    }

    /// A POST of a JSON body. **This changes the hub's settings.**
    pub async fn post_value(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, HubError> {
        let text = body.to_string();
        with_timeout(REQUEST_TIMEOUT, async {
            let mut stream = self.connect().await?;
            call(
                &mut stream,
                &self.host_header(),
                self.bearer(),
                "POST",
                path,
                Some(&text),
            )
            .await
        })
        .await
    }

    pub async fn status(&self) -> Result<HubStatus, HubError> {
        self.get("/api/status").await
    }

    pub async fn activities(&self) -> Result<Vec<Activity>, HubError> {
        Ok(self
            .get::<ActivityList>("/api/activities")
            .await?
            .activities)
    }

    pub async fn current_activity(&self) -> Result<ActivityState, HubError> {
        self.get("/api/current_activity").await
    }

    /// Starts an activity. **This switches real equipment.**
    pub async fn start_activity(&self, activity_id: &str) -> Result<Accepted, HubError> {
        with_timeout(REQUEST_TIMEOUT, async {
            let mut stream = self.connect().await?;
            start_activity_on(&mut stream, &self.host_header(), self.bearer(), activity_id).await
        })
        .await
    }

    /// Powers the hub's activity off. **This switches real equipment.**
    pub async fn power_off(&self) -> Result<Accepted, HubError> {
        with_timeout(REQUEST_TIMEOUT, async {
            let mut stream = self.connect().await?;
            power_off_on(&mut stream, &self.host_header(), self.bearer()).await
        })
        .await
    }

    /// Opens the `/ws` event stream. Its first event is a `Snapshot`.
    pub async fn events(&self) -> Result<EventStream, HubError> {
        with_timeout(REQUEST_TIMEOUT, async {
            let stream = self.connect().await?;
            let ws =
                ws::WebSocket::connect(stream, &self.host_header(), "/ws", self.bearer()).await?;
            Ok(EventStream {
                ws,
                host: self.host.clone(),
            })
        })
        .await
    }
}

pub struct EventStream {
    ws: ws::WebSocket<Async<TcpStream>>,
    host: String,
}

impl EventStream {
    /// Waits for the next event. `Ok(None)` means the hub closed the stream (for example
    /// because the token was revoked); any `Err` also ends it. Reconnect in both cases.
    pub async fn next(&mut self) -> Result<Option<HubEvent>, HubError> {
        loop {
            let frames = self.ws.frames_received();
            match with_timeout(EVENT_SILENCE_TIMEOUT, self.ws.next_text()).await {
                Ok(Some(text)) => {
                    // Hub messages carry state, never credentials.
                    log::trace!("{} ws: {text}", self.host);
                    return HubEvent::parse(&text).map(Some);
                }
                Ok(None) => return Ok(None),
                // An idle hub sends only pings. They are answered inside `next_text` and
                // show that the connection is alive, so keep waiting.
                Err(HubError::Timeout) if self.ws.frames_received() != frames => {}
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::MockStream;
    use super::*;
    use futures_lite::future::block_on;

    // Recorded from the real hubs (Harmony-NG 4.0.0) on 2026-12-10 with read-only GETs.
    const STATUS: &str = include_str!("../../tests/fixtures/status.json");
    const ACTIVITIES: &str = include_str!("../../tests/fixtures/activities.json");
    const CURRENT_IDLE: &str = include_str!("../../tests/fixtures/current_activity_idle.json");
    const WS_SNAPSHOT: &str = include_str!("../../tests/fixtures/ws_snapshot.json");

    fn http_ok(body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: application/json; charset=utf-8\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    fn http_status(status: u16, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    #[test]
    fn reads_recorded_status() {
        let mut stream = MockStream::new(http_ok(STATUS));
        let status: HubStatus = block_on(call(
            &mut stream,
            "h:8089",
            Some("pat_test"),
            "GET",
            "/api/status",
            None,
        ))
        .unwrap();
        assert_eq!(status.hub_name, "Theatre Hub");
        assert_eq!(status.version, "4.0.0");
        assert_eq!(status.api_version, 2);
        assert!(status.auth_enabled);
        assert_eq!(status.role.as_deref(), Some("admin"));
        let sent = String::from_utf8(stream.written).unwrap();
        assert!(sent.starts_with("GET /api/status HTTP/1.1\r\n"));
        assert!(sent.contains("\r\nAuthorization: Bearer pat_test\r\n"));
    }

    #[test]
    fn reads_recorded_activities_in_display_order() {
        let mut stream = MockStream::new(http_ok(ACTIVITIES));
        let list: ActivityList =
            block_on(call(&mut stream, "h", None, "GET", "/api/activities", None)).unwrap();
        let names: Vec<&str> = list.activities.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Watch Apple TV",
                "Play Switch 2",
                "Play Xbox",
                "SAT/CAT TV",
                "SA/CD",
                "Listen to Vinyls",
                "Control the Sony Reciever",
                "Play PS3"
            ]
        );
        assert_eq!(
            list.activities[2],
            Activity {
                id: "1".into(),
                name: "Play Xbox".into()
            }
        );
    }

    #[test]
    fn reads_recorded_idle_state() {
        let mut stream = MockStream::new(http_ok(CURRENT_IDLE));
        let state: ActivityState = block_on(call(
            &mut stream,
            "h",
            None,
            "GET",
            "/api/current_activity",
            None,
        ))
        .unwrap();
        assert_eq!(state.state, RunState::Idle);
        assert_eq!(state.current(), None);
        assert_eq!(state.queued, None);
    }

    #[test]
    fn missing_token_is_reported_as_401() {
        let mut stream = MockStream::new(http_status(401, ""));
        let err = block_on(call::<_, HubStatus>(
            &mut stream,
            "h",
            None,
            "GET",
            "/api/status",
            None,
        ))
        .err()
        .unwrap();
        assert!(matches!(err, HubError::Api { status: 401, .. }));
    }

    // The start and power-off answers below are the examples of API.md 4.3 and 4.4: they are
    // not recorded, because sending them to a real hub switches equipment.
    #[test]
    fn start_activity_posts_json_and_reads_the_answer() {
        let mut stream = MockStream::new(http_ok(r#"{"success": true, "state": "starting"}"#));
        let got = block_on(start_activity_on(
            &mut stream,
            "h:8089",
            Some("pat_test"),
            "2",
        ))
        .unwrap();
        assert_eq!(got, Accepted::Starting);
        let sent = String::from_utf8(stream.written).unwrap();
        assert!(sent.starts_with("POST /api/activity HTTP/1.1\r\n"));
        assert!(sent.contains("\r\nContent-Type: application/json\r\n"));
        assert!(sent.ends_with("\r\n\r\n{\"activity\":\"2\"}"));
    }

    #[test]
    fn start_activity_while_busy_is_queued() {
        let mut stream = MockStream::new(http_ok(r#"{"success": true, "state": "queued"}"#));
        assert_eq!(
            block_on(start_activity_on(&mut stream, "h", None, "2")).unwrap(),
            Accepted::Queued
        );
    }

    #[test]
    fn start_of_unknown_activity_is_an_api_error() {
        let mut stream = MockStream::new(http_status(
            500,
            r#"{"ok": false, "error": "Could not build the transition"}"#,
        ));
        match block_on(start_activity_on(&mut stream, "h", None, "999")) {
            Err(HubError::Api {
                status: 500,
                message,
            }) => assert_eq!(message, "Could not build the transition"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn power_off_posts_an_empty_json_object() {
        let mut stream = MockStream::new(http_ok(r#"{"success": true, "state": "stopping"}"#));
        assert_eq!(
            block_on(power_off_on(&mut stream, "h", None)).unwrap(),
            Accepted::Stopping
        );
        let sent = String::from_utf8(stream.written).unwrap();
        assert!(sent.starts_with("POST /api/poweroff HTTP/1.1\r\n"));
        assert!(sent.ends_with("\r\n\r\n{}"));
    }

    #[test]
    fn parses_recorded_snapshot() {
        let event = HubEvent::parse(WS_SNAPSHOT).unwrap();
        let HubEvent::Snapshot {
            activity_state: Some(state),
        } = event
        else {
            panic!("unexpected: {event:?}");
        };
        assert_eq!(state.state, RunState::Idle);
        assert_eq!(state.current(), None);
    }

    #[test]
    fn parses_activity_state_event() {
        // API.md 10.8: starting activity 123456's successor, power off queued behind it.
        let text = r#"{"type":"activity_state","seq":17,"ts":1762387200,"activity":"123456","state":1,"stateName":"starting","busy":true,"sending":true,"queued":"-1"}"#;
        let HubEvent::ActivityState(state) = HubEvent::parse(text).unwrap() else {
            panic!()
        };
        assert_eq!(state.state, RunState::Starting);
        assert_eq!(state.current(), Some("123456"));
        assert_eq!(state.queued.as_deref(), Some("-1"));
        assert!(state.busy);
    }

    #[test]
    fn parses_config_changed_and_unknown_events() {
        let text = r#"{"type": "config_changed", "seq": 19, "ts": 1762387200, "files": ["devices", "activities"]}"#;
        assert_eq!(
            HubEvent::parse(text).unwrap(),
            HubEvent::ConfigChanged {
                files: vec!["devices".into(), "activities".into()]
            }
        );
        assert_eq!(
            HubEvent::parse(r#"{"type":"bt_status","seq":20,"ts":1}"#).unwrap(),
            HubEvent::Other("bt_status".into())
        );
        assert!(HubEvent::parse("{}").is_err());
        assert!(HubEvent::parse("not json").is_err());
    }

    #[test]
    fn parses_activity_progress() {
        // API.md 10.9
        let text = r#"{"type":"activity_progress","seq":18,"ts":1762387200,"activity":"123456","activityId":"123456","state":"starting","stateCode":1,"step":2,"currentStep":2,"total":6,"totalSteps":6,"desc":"TV PowerOn","stepDesc":"TV PowerOn"}"#;
        assert_eq!(
            HubEvent::parse(text).unwrap(),
            HubEvent::ActivityProgress {
                activity: "123456".into(),
                state: RunState::Starting
            }
        );
    }

    #[test]
    fn snapshot_without_activity_state() {
        let event =
            HubEvent::parse(r#"{"type":"snapshot","activity_state":null,"seq":1,"ts":1}"#).unwrap();
        assert_eq!(
            event,
            HubEvent::Snapshot {
                activity_state: None
            }
        );
    }
}
