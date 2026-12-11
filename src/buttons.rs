//! The remote's keys as Matter buttons (SPEC.md 3.6).
//!
//! The hub sends a plugin each press of a key bound to one of the plugin's commands, as a
//! datagram on the plugin's socket (Harmony-NG docs/PLUGINS.md, "UNIX Domain Datagram IPC
//! Protocol"). The bridge's plugin device has the commands `Button1` to `Button8`; each
//! configured button is a Generic Switch endpoint, and a key press becomes the Switch
//! cluster's events, which Home apps use to start automations.

#![cfg_attr(not(unix), allow(dead_code))]

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rs_matter::utils::sync::Notification;

/// Endpoint of the first button: 2 to 8 sit between the Aggregator (1) and the Rocker (9),
/// before the activities (from 10), so they never move when activities come and go.
pub const FIRST_BUTTON_ENDPOINT: u16 = 2;
pub const MAX_BUTTONS: usize = 7;

/// Most presses one multi-press counts: a single or a double press.
pub const MULTI_PRESS_MAX: u8 = 2;
/// A new press this soon after a release belongs to the same multi-press.
pub const MULTI_PRESS_WINDOW: Duration = Duration::from_millis(400);
/// A key held this long is a long press.
pub const LONG_PRESS: Duration = Duration::from_millis(700);
/// A key held with no repeat or release for this long was released: the release was lost
/// (the hub uses the same 2 s, API.md 7.6).
pub const LOST_RELEASE: Duration = Duration::from_secs(2);

/// What the hub says about a key (the datagram's `action`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Press,
    Repeat,
    Release,
    /// A press and its release at once: the web UI, MQTT, an activity step.
    Tap,
}

impl Action {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "press" => Some(Self::Press),
            "repeat" => Some(Self::Repeat),
            "release" => Some(Self::Release),
            "tap" => Some(Self::Tap),
            _ => None,
        }
    }
}

/// The Switch cluster events of a momentary switch with release, long and multi-press
/// detection. Position 1 is pressed, 0 released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchEvent {
    InitialPress,
    LongPress,
    ShortRelease,
    LongRelease,
    MultiPressOngoing(u8),
    MultiPressComplete(u8),
}

#[derive(Debug, Clone, Copy, Default)]
enum Phase {
    #[default]
    Idle,
    /// Held: since when, last word from the hub, the press's number in the multi-press, and
    /// whether LongPress was sent.
    Down {
        since: Instant,
        last: Instant,
        count: u8,
        long: bool,
    },
    /// Released after `count` short presses; another may follow until the window ends.
    Up { since: Instant, count: u8 },
}

/// One button's press detection.
#[derive(Debug, Clone, Copy, Default)]
pub struct Button {
    phase: Phase,
}

impl Button {
    /// Whether the button is held: the Switch cluster's CurrentPosition.
    pub fn pressed(&self) -> bool {
        matches!(self.phase, Phase::Down { .. })
    }

    pub fn input(&mut self, action: Action, now: Instant) -> Vec<SwitchEvent> {
        let mut out = self.tick(now);
        match action {
            Action::Press | Action::Repeat => self.down(now, &mut out),
            Action::Release => self.up(now, &mut out),
            Action::Tap => {
                self.down(now, &mut out);
                self.up(now, &mut out);
            }
        }
        out
    }

    fn down(&mut self, now: Instant, out: &mut Vec<SwitchEvent>) {
        match &mut self.phase {
            // A repeat while held, or a second press of a held key whose release was lost.
            Phase::Down { last, .. } => *last = now,
            Phase::Idle => {
                self.phase = Phase::Down {
                    since: now,
                    last: now,
                    count: 1,
                    long: false,
                };
                out.push(SwitchEvent::InitialPress);
            }
            Phase::Up { count, .. } => {
                let count = *count + 1;
                self.phase = Phase::Down {
                    since: now,
                    last: now,
                    count,
                    long: false,
                };
                out.push(SwitchEvent::InitialPress);
                out.push(SwitchEvent::MultiPressOngoing(count));
            }
        }
    }

    fn up(&mut self, now: Instant, out: &mut Vec<SwitchEvent>) {
        let Phase::Down { count, long, .. } = self.phase else {
            return; // a release of a press already ended
        };
        if long {
            out.push(SwitchEvent::LongRelease);
            self.phase = Phase::Idle;
        } else {
            out.push(SwitchEvent::ShortRelease);
            if count >= MULTI_PRESS_MAX {
                // No more presses can count: end the multi-press now rather than wait.
                out.push(SwitchEvent::MultiPressComplete(count));
                self.phase = Phase::Idle;
            } else {
                self.phase = Phase::Up { since: now, count };
            }
        }
    }

    /// When [`tick`](Self::tick) has something to do, if anything.
    pub fn deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Idle => None,
            Phase::Down {
                since, last, long, ..
            } => {
                let lost = last + LOST_RELEASE;
                Some(if long {
                    lost
                } else {
                    lost.min(since + LONG_PRESS)
                })
            }
            Phase::Up { since, .. } => Some(since + MULTI_PRESS_WINDOW),
        }
    }

    /// Sends what time alone decides: a long press, a lost release, the end of a multi-press.
    pub fn tick(&mut self, now: Instant) -> Vec<SwitchEvent> {
        let mut out = Vec::new();
        if let Phase::Down {
            since,
            long: long @ false,
            ..
        } = &mut self.phase
            && now >= *since + LONG_PRESS
        {
            *long = true;
            out.push(SwitchEvent::LongPress);
        }
        match self.phase {
            Phase::Down { last, .. } if now >= last + LOST_RELEASE => self.up(now, &mut out),
            Phase::Up { since, count } if now >= since + MULTI_PRESS_WINDOW => {
                out.push(SwitchEvent::MultiPressComplete(count));
                self.phase = Phase::Idle;
            }
            _ => {}
        }
        out
    }
}

/// The button a datagram's `command` names: `Button1` is 0.
pub fn button_index(command: &str, count: usize) -> Option<usize> {
    let n: usize = command.strip_prefix("Button")?.parse().ok()?;
    (1..=count).contains(&n).then(|| n - 1)
}

/// Switch events waiting for the Matter side, with their endpoint and the button's position
/// after the event.
#[derive(Default)]
pub struct EventQueue {
    pub events: Mutex<VecDeque<(u16, SwitchEvent, bool)>>,
    pub wake: Notification,
    /// The rocker keys' events also go to the Rocker, when there is one.
    pub rocker: Option<crate::rocker::RockerQueue>,
}

impl EventQueue {
    pub fn new(rocker: bool) -> Self {
        Self {
            rocker: rocker.then(crate::rocker::RockerQueue::new),
            ..Self::default()
        }
    }

    fn push(&self, index: usize, events: Vec<SwitchEvent>, pressed: bool) {
        if events.is_empty() {
            return;
        }
        if let Some(rocker) = &self.rocker {
            rocker.push(index, &events);
        }
        let endpoint = FIRST_BUTTON_ENDPOINT + index as u16;
        let mut queue = self.events.lock().unwrap();
        for event in events {
            log::info!("button {}: {event:?}", index + 1);
            queue.push_back((endpoint, event, pressed));
        }
        drop(queue);
        self.wake.notify();
    }
}

#[derive(serde::Deserialize)]
struct Datagram {
    command: String,
    action: String,
    /// The code typed in the hub's pairing dialog (`finish_pair`).
    #[serde(default)]
    pin: Option<serde_json::Value>,
}

/// The hub's pairing dialog (docs/PLUGINS.md, Pairing Protocol): the plugin answers in
/// `<socket>.status`, written whole with a rename.
fn pairing(
    d: &Datagram,
    socket: &std::path::Path,
    controller: Option<&crate::controller::Controller>,
) {
    let (ok, stage, message) = match (d.action.as_str(), controller) {
        (_, None) => (
            false,
            "error",
            "Pairing is off: the Rocker is turned off (rocker = false)".to_string(),
        ),
        ("start_pair", Some(_)) => (
            true,
            "pin_required",
            "Enter the Matter pairing code of the lamp or blind. In Apple Home: the device's \
             Accessory Settings, Turn On Pairing Mode."
                .to_string(),
        ),
        ("finish_pair", Some(c)) => {
            let code = match &d.pin {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => String::new(),
            };
            match c.request(&code) {
                Ok(()) => (
                    true,
                    "pairing",
                    "Pairing started. It takes up to a minute; the plugin log says when the \
                     Dimmer controls the device."
                        .to_string(),
                ),
                Err(e) => (false, "error", format!("{e}: check the code")),
            }
        }
        (other, _) => (false, "error", format!("unknown pairing action {other}")),
    };
    let status = serde_json::json!({
        "ok": ok, "action": d.action, "stage": stage, "message": message, "paired": false,
    });
    let path = socket.with_extension("status");
    let tmp = socket.with_extension("status.tmp");
    if let Err(e) =
        std::fs::write(&tmp, status.to_string()).and_then(|()| std::fs::rename(&tmp, &path))
    {
        log::warn!("pairing: cannot write {}: {e}", path.display());
    }
}

/// Reads the hub's datagrams on the plugin socket and turns them into switch events.
/// Never returns.
#[cfg(unix)]
pub async fn listen(
    socket: std::path::PathBuf,
    count: usize,
    queue: &EventQueue,
    controller: Option<&crate::controller::Controller>,
) {
    use async_io::{Async, Timer};
    use futures_lite::future;
    use std::os::unix::net::UnixDatagram;

    // hub_daemon removes the old socket before it starts the plugin; a bridge restart
    // inside the process must do it itself.
    let _ = std::fs::remove_file(&socket);
    let sock = match Async::<UnixDatagram>::bind(&socket) {
        Ok(sock) => sock,
        Err(e) => {
            log::warn!("buttons: cannot listen on {}: {e}", socket.display());
            return future::pending().await;
        }
    };
    log::info!("buttons: listening for {count} remote keys");
    let mut buttons = vec![Button::default(); count];
    let mut buf = vec![0u8; 4096];
    loop {
        let deadline = buttons.iter().filter_map(Button::deadline).min();
        let received = future::or(async { Some(sock.recv(&mut buf).await) }, async {
            match deadline {
                Some(at) => {
                    Timer::at(at).await;
                    None
                }
                None => future::pending().await,
            }
        })
        .await;
        let now = Instant::now();
        match received {
            Some(Ok(n)) => match serde_json::from_slice::<Datagram>(&buf[..n]) {
                Ok(d) if d.command == "pair" => pairing(&d, &socket, controller),
                Ok(d) => match (button_index(&d.command, count), Action::parse(&d.action)) {
                    (Some(i), Some(action)) => {
                        let events = buttons[i].input(action, now);
                        queue.push(i, events, buttons[i].pressed());
                    }
                    _ => log::warn!("buttons: no button for {} {}", d.command, d.action),
                },
                Err(e) => log::warn!("buttons: unreadable datagram: {e}"),
            },
            Some(Err(e)) => log::warn!("buttons: {e}"),
            None => {}
        }
        for (i, button) in buttons.iter_mut().enumerate() {
            let events = button.tick(now);
            queue.push(i, events, button.pressed());
        }
    }
}

/// No plugin socket off Unix: the buttons exist but nothing presses them.
#[cfg(not(unix))]
pub async fn listen(
    socket: std::path::PathBuf,
    _count: usize,
    _queue: &EventQueue,
    _controller: Option<&crate::controller::Controller>,
) {
    log::warn!(
        "buttons: {} not used: plugin sockets need a Unix system (the hub)",
        socket.display()
    );
    futures_lite::future::pending().await
}

#[cfg(test)]
mod tests {
    use super::SwitchEvent::*;
    use super::*;

    fn ms(t0: Instant, n: u64) -> Instant {
        t0 + Duration::from_millis(n)
    }

    /// Feeds inputs and ticks every 10 ms up to `end` ms; returns all events.
    fn run(inputs: &[(u64, Action)], end: u64) -> Vec<SwitchEvent> {
        let t0 = Instant::now();
        let mut b = Button::default();
        let mut out = Vec::new();
        let mut next = inputs.iter().peekable();
        for t in (0..=end).step_by(10) {
            while let Some((at, action)) = next.peek() {
                if *at > t {
                    break;
                }
                out.extend(b.input(*action, ms(t0, *at)));
                next.next();
            }
            out.extend(b.tick(ms(t0, t)));
        }
        out
    }

    #[test]
    fn single_press() {
        use Action::*;
        assert_eq!(
            run(&[(0, Press), (100, Repeat), (150, Release)], 1000),
            [InitialPress, ShortRelease, MultiPressComplete(1)]
        );
    }

    #[test]
    fn double_press_completes_at_the_second_release() {
        use Action::*;
        assert_eq!(
            run(
                &[(0, Press), (100, Release), (300, Press), (400, Release)],
                1000
            ),
            [
                InitialPress,
                ShortRelease,
                InitialPress,
                MultiPressOngoing(2),
                ShortRelease,
                MultiPressComplete(2)
            ]
        );
    }

    #[test]
    fn presses_far_apart_are_two_single_presses() {
        use Action::*;
        assert_eq!(
            run(&[(0, Tap), (800, Tap)], 2000),
            [
                InitialPress,
                ShortRelease,
                MultiPressComplete(1),
                InitialPress,
                ShortRelease,
                MultiPressComplete(1)
            ]
        );
    }

    #[test]
    fn long_press() {
        use Action::*;
        let mut inputs = vec![(0, Press)];
        inputs.extend((1..12).map(|i| (i * 100, Repeat)));
        inputs.push((1250, Release));
        assert_eq!(run(&inputs, 3000), [InitialPress, LongPress, LongRelease]);
    }

    #[test]
    fn a_lost_release_ends_the_press() {
        use Action::*;
        assert_eq!(
            run(&[(0, Press)], 3000),
            [InitialPress, LongPress, LongRelease]
        );
    }

    #[test]
    fn deadline_is_when_tick_acts() {
        let t0 = Instant::now();
        let mut b = Button::default();
        assert_eq!(b.deadline(), None);
        b.input(Action::Press, t0);
        assert_eq!(b.deadline(), Some(t0 + LONG_PRESS));
        b.input(Action::Release, ms(t0, 100));
        assert_eq!(b.deadline(), Some(ms(t0, 100) + MULTI_PRESS_WINDOW));
    }

    #[test]
    fn button_commands() {
        assert_eq!(button_index("Button1", 4), Some(0));
        assert_eq!(button_index("Button4", 4), Some(3));
        assert_eq!(button_index("Button5", 4), None);
        assert_eq!(button_index("Button0", 4), None);
        assert_eq!(button_index("Home", 4), None);
    }
}
