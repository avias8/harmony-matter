//! What the bridge shows to Matter, and how hub events and Matter commands change it.
//!
//! Pure logic, no I/O. The rules are those of SPEC.md 3.3: the activities of one hub are
//! mutually exclusive, and the state comes from the hub.

use crate::hub::{ActivityState, HubEvent, RunState};

/// One bridged endpoint: an activity of a hub.
#[derive(Debug, Clone, PartialEq)]
pub struct Slot {
    pub endpoint: u16,
    /// Index of the hub in the configuration.
    pub hub: usize,
    pub activity_id: String,
    /// The name shown in Home apps.
    pub label: String,
}

/// What a hub has to do after a Matter command.
#[derive(Debug, Clone, PartialEq)]
pub enum HubCommand {
    Start(String),
    PowerOff,
}

#[derive(Debug, Clone, Default)]
struct HubView {
    /// The hub's event stream is connected.
    reachable: bool,
    /// The activity shown as On: the hub's current one, or the one it is switching to.
    shown: Option<String>,
}

/// A change to tell Matter subscribers about.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Change {
    pub endpoint: u16,
    pub on_off: bool,
    pub reachable: bool,
}

#[derive(Debug)]
pub struct BridgeState {
    slots: Vec<Slot>,
    hubs: Vec<HubView>,
    /// `(on, reachable)` per slot as last handed out by `take_changes`.
    reported: Vec<(bool, bool)>,
}

impl BridgeState {
    pub fn new(slots: Vec<Slot>, hub_count: usize) -> Self {
        let reported = vec![(false, false); slots.len()];
        Self {
            slots,
            hubs: vec![HubView::default(); hub_count],
            reported,
        }
    }

    #[cfg(test)]
    pub fn slots(&self) -> &[Slot] {
        &self.slots
    }

    fn slot(&self, endpoint: u16) -> Option<&Slot> {
        self.slots.iter().find(|s| s.endpoint == endpoint)
    }

    fn slot_values(&self, slot: &Slot) -> (bool, bool) {
        let hub = &self.hubs[slot.hub];
        (
            hub.shown.as_deref() == Some(slot.activity_id.as_str()),
            hub.reachable,
        )
    }

    pub fn is_on(&self, endpoint: u16) -> Option<bool> {
        self.slot(endpoint).map(|s| self.slot_values(s).0)
    }

    pub fn reachable(&self, endpoint: u16) -> Option<bool> {
        self.slot(endpoint).map(|s| self.slot_values(s).1)
    }

    pub fn label(&self, endpoint: u16) -> Option<&str> {
        self.slot(endpoint).map(|s| s.label.as_str())
    }

    /// A Matter On or Off command for an endpoint. Changes what is shown at once (the hub
    /// confirms or corrects it through its events) and returns what the hub has to do.
    ///
    /// On starts the activity, also when it is already shown: starting the running activity
    /// is harmless on the hub and repairs a wrong view. Off powers the hub off only when
    /// this activity is the one shown; Off for any other activity changes nothing.
    pub fn command(&mut self, endpoint: u16, on: bool) -> Option<(usize, HubCommand)> {
        let slot = self.slot(endpoint)?.clone();
        let hub = &mut self.hubs[slot.hub];
        if on {
            hub.shown = Some(slot.activity_id.clone());
            Some((slot.hub, HubCommand::Start(slot.activity_id)))
        } else if hub.shown.as_deref() == Some(slot.activity_id.as_str()) {
            hub.shown = None;
            Some((slot.hub, HubCommand::PowerOff))
        } else {
            None
        }
    }

    /// The hub's activity state, from REST or an event. Only a settled state (running or
    /// idle) says which activity is current: while starting, `activity` is still the
    /// previous one (API.md 10.8), so a transitional state changes nothing here.
    pub fn hub_state(&mut self, hub: usize, state: &ActivityState) {
        match state.state {
            RunState::Idle | RunState::Running => {
                self.hubs[hub].shown = state.current().map(str::to_string);
            }
            RunState::Starting | RunState::Stopping | RunState::Unknown(_) => {}
        }
    }

    /// A step of a running switch. It names the target, so a switch started from the remote
    /// or another app shows up before it has finished.
    fn hub_progress(&mut self, hub: usize, activity: &str, state: RunState) {
        match state {
            RunState::Starting if self.knows(hub, activity) => {
                self.hubs[hub].shown = Some(activity.to_string());
            }
            RunState::Stopping if activity == "-1" => self.hubs[hub].shown = None,
            _ => {}
        }
    }

    fn knows(&self, hub: usize, activity: &str) -> bool {
        self.slots
            .iter()
            .any(|s| s.hub == hub && s.activity_id == activity)
    }

    /// An event of the hub's stream. Receiving one means the hub is reachable.
    pub fn hub_event(&mut self, hub: usize, event: &HubEvent) {
        self.hubs[hub].reachable = true;
        match event {
            HubEvent::Snapshot {
                activity_state: Some(state),
            }
            | HubEvent::ActivityState(state) => self.hub_state(hub, state),
            HubEvent::ActivityProgress { activity, state } => {
                self.hub_progress(hub, activity, *state)
            }
            HubEvent::Snapshot {
                activity_state: None,
            }
            | HubEvent::ConfigChanged { .. }
            | HubEvent::Other(_) => {}
        }
    }

    pub fn set_reachable(&mut self, hub: usize, reachable: bool) {
        self.hubs[hub].reachable = reachable;
    }

    /// The endpoints whose values differ from what was handed out last time.
    pub fn take_changes(&mut self) -> Vec<Change> {
        let mut changes = Vec::new();
        for i in 0..self.slots.len() {
            let now = self.slot_values(&self.slots[i]);
            let before = std::mem::replace(&mut self.reported[i], now);
            if now != before {
                changes.push(Change {
                    endpoint: self.slots[i].endpoint,
                    on_off: now.0 != before.0,
                    reachable: now.1 != before.1,
                });
            }
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(endpoint: u16, hub: usize, id: &str) -> Slot {
        Slot {
            endpoint,
            hub,
            activity_id: id.into(),
            label: format!("activity {id}"),
        }
    }

    /// Hub 0 has activities 1 and 2 on endpoints 10 and 11; hub 1 has activity 1 on 12.
    fn state() -> BridgeState {
        BridgeState::new(
            vec![slot(10, 0, "1"), slot(11, 0, "2"), slot(12, 1, "1")],
            2,
        )
    }

    fn hub(activity: &str, state: RunState) -> ActivityState {
        ActivityState {
            activity: activity.into(),
            state,
            busy: false,
            queued: None,
            sending: false,
        }
    }

    fn on(s: &BridgeState) -> Vec<u16> {
        s.slots()
            .iter()
            .filter(|x| s.is_on(x.endpoint) == Some(true))
            .map(|x| x.endpoint)
            .collect()
    }

    #[test]
    fn starts_off_and_unreachable() {
        let mut s = state();
        assert!(on(&s).is_empty());
        assert_eq!(s.reachable(10), Some(false));
        assert_eq!(s.is_on(99), None);
        assert!(s.take_changes().is_empty());
    }

    #[test]
    fn on_starts_the_activity_and_shows_it_at_once() {
        let mut s = state();
        assert_eq!(
            s.command(10, true),
            Some((0, HubCommand::Start("1".into())))
        );
        assert_eq!(on(&s), [10]);
        // Switching to another activity of the same hub turns the first one off.
        assert_eq!(
            s.command(11, true),
            Some((0, HubCommand::Start("2".into())))
        );
        assert_eq!(on(&s), [11]);
        // The other hub is independent, also with the same activity id.
        assert_eq!(
            s.command(12, true),
            Some((1, HubCommand::Start("1".into())))
        );
        assert_eq!(on(&s), [11, 12]);
    }

    #[test]
    fn off_powers_off_only_the_shown_activity() {
        let mut s = state();
        s.hub_state(0, &hub("2", RunState::Running));
        assert_eq!(
            s.command(10, false),
            None,
            "Off for an activity that is not running"
        );
        assert_eq!(on(&s), [11]);
        assert_eq!(s.command(11, false), Some((0, HubCommand::PowerOff)));
        assert!(on(&s).is_empty());
        assert_eq!(s.command(11, false), None, "already off");
    }

    #[test]
    fn unknown_endpoint_is_ignored() {
        let mut s = state();
        assert_eq!(s.command(99, true), None);
    }

    #[test]
    fn settled_hub_state_is_the_truth() {
        let mut s = state();
        s.command(10, true);
        // Someone used the remote: the hub ends up in activity 2.
        s.hub_state(0, &hub("2", RunState::Running));
        assert_eq!(on(&s), [11]);
        s.hub_state(0, &hub("-1", RunState::Idle));
        assert!(on(&s).is_empty());
    }

    #[test]
    fn a_transitional_state_does_not_undo_the_command() {
        let mut s = state();
        s.hub_state(0, &hub("2", RunState::Running));
        s.command(10, true);
        // While starting, the hub still reports the previous activity.
        s.hub_state(0, &hub("2", RunState::Starting));
        assert_eq!(on(&s), [10]);
        s.hub_state(0, &hub("1", RunState::Running));
        assert_eq!(on(&s), [10]);
    }

    #[test]
    fn progress_shows_a_switch_started_elsewhere() {
        let mut s = state();
        s.hub_event(
            0,
            &HubEvent::ActivityProgress {
                activity: "2".into(),
                state: RunState::Starting,
            },
        );
        assert_eq!(on(&s), [11]);
        // A power off names "-1".
        s.hub_event(
            0,
            &HubEvent::ActivityProgress {
                activity: "-1".into(),
                state: RunState::Stopping,
            },
        );
        assert!(on(&s).is_empty());
        // Steps this bridge cannot place change nothing.
        s.hub_event(
            0,
            &HubEvent::ActivityProgress {
                activity: "77".into(),
                state: RunState::Starting,
            },
        );
        s.hub_event(
            0,
            &HubEvent::ActivityProgress {
                activity: "2".into(),
                state: RunState::Stopping,
            },
        );
        assert!(on(&s).is_empty());
    }

    #[test]
    fn events_make_the_hub_reachable_and_changes_are_reported_once() {
        let mut s = state();
        s.hub_event(
            0,
            &HubEvent::Snapshot {
                activity_state: Some(hub("1", RunState::Running)),
            },
        );
        assert_eq!(
            s.take_changes(),
            [
                Change {
                    endpoint: 10,
                    on_off: true,
                    reachable: true
                },
                Change {
                    endpoint: 11,
                    on_off: false,
                    reachable: true
                },
            ]
        );
        assert!(s.take_changes().is_empty());
        s.command(11, true);
        assert_eq!(
            s.take_changes(),
            [
                Change {
                    endpoint: 10,
                    on_off: true,
                    reachable: false
                },
                Change {
                    endpoint: 11,
                    on_off: true,
                    reachable: false
                },
            ]
        );
        s.set_reachable(0, false);
        assert_eq!(s.take_changes().len(), 2);
        assert_eq!(s.reachable(12), Some(false));
    }
}
