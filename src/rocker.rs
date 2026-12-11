//! The remote's dimmer rocker as a Matter dimmer switch and window covering controller
//! (SPEC.md 3.7).
//!
//! The Rocker endpoint has a Binding cluster: a Matter controller writes there which lamps
//! and blinds the rocker drives. A tap steps them one step, a hold moves them until the key
//! is released: Level Control commands for lamps, Window Covering commands for blinds. The
//! bridge opens a CASE session to each bound device itself, as a wall switch would.
//!
//! The rocker's keys are buttons 5 and 6 (`RockerUp`, `RockerDown`, remote_keys.rs); their
//! Generic Switch endpoints stay, so a Home app that cannot write bindings can still use them.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use rs_matter::Matter;
use rs_matter::crypto::Crypto;
use rs_matter::dm::clusters::binding::{Binding, Bindings};
use rs_matter::dm::clusters::decl::level_control::{
    self, LevelControlClient as _, MoveModeEnum, OptionsBitmap, StepModeEnum,
};
use rs_matter::dm::clusters::decl::on_off::{self, OnOffClient as _};
use rs_matter::dm::clusters::decl::window_covering::{self, WindowCoveringClient as _};
use rs_matter::error::Error;
use rs_matter::sc::ExchangeInitiator as _;
use rs_matter::tlv::Nullable;
use rs_matter::transport::exchange::Exchange;
use rs_matter::utils::sync::Notification;

use crate::buttons::SwitchEvent;

/// The Rocker's endpoint: after the buttons (2 to 8), before the activities (from 10).
pub const ROCKER_ENDPOINT: u16 = 9;

/// Binding entries the Rocker holds: two per fabric of the five a node can have.
pub const MAX_BINDINGS: usize = 10;

/// The buttons the rocker's keys press (0-based): `Button5` and `Button6`.
pub const UP_BUTTON: usize = 4;
pub const DOWN_BUTTON: usize = 5;

/// A tap moves a lamp by this much of its 254 levels (about 10 %).
pub const LEVEL_STEP: u8 = 25;
/// A hold moves a lamp at this many levels per second (about 25 % a second).
pub const LEVEL_RATE: u8 = 64;
/// A tap moves blinds by this much (100ths of a percent: 10 %).
pub const LIFT_STEP: u16 = 1000;
/// Longest wait for one bound device, so a dead one does not hold up the others.
const SEND_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    /// Brighter, or blinds open.
    Up,
    /// Dimmer, or blinds closed.
    Down,
}

/// What a key press asks of the bound devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Step(Dir),
    Move(Dir),
    Stop,
}

/// The act for a switch event of a rocker key: a tap steps on its release, a hold moves
/// from the moment it counts as long, and its release stops.
pub fn act_for(dir: Dir, event: SwitchEvent) -> Option<Act> {
    match event {
        SwitchEvent::ShortRelease => Some(Act::Step(dir)),
        SwitchEvent::LongPress => Some(Act::Move(dir)),
        SwitchEvent::LongRelease => Some(Act::Stop),
        _ => None,
    }
}

/// How a bound device is driven, from the cluster its binding names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Level,
    Covering,
    OnOff,
}

pub fn target_for(cluster: Option<u32>) -> Option<Target> {
    match cluster {
        // A binding without a cluster: the dimmer's own kind of target.
        None => Some(Target::Level),
        Some(c) if c == level_control::FULL_CLUSTER.id => Some(Target::Level),
        Some(c) if c == window_covering::FULL_CLUSTER.id => Some(Target::Covering),
        Some(c) if c == on_off::FULL_CLUSTER.id => Some(Target::OnOff),
        Some(_) => None,
    }
}

/// Where a tap moves blinds: 0 is fully open, 10000 fully closed.
pub fn lift_step(current: Option<u16>, dir: Dir) -> u16 {
    match (current, dir) {
        (Some(now), Dir::Up) => now.saturating_sub(LIFT_STEP),
        (Some(now), Dir::Down) => now.saturating_add(LIFT_STEP).min(10000),
        // Position not known: all the way.
        (None, Dir::Up) => 0,
        (None, Dir::Down) => 10000,
    }
}

/// Rocker key events waiting to be sent.
#[derive(Default)]
pub struct RockerQueue {
    events: Mutex<VecDeque<(Dir, SwitchEvent)>>,
    wake: Notification,
}

impl RockerQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the events of button `index`, if it is one of the rocker's.
    pub fn push(&self, index: usize, events: &[SwitchEvent]) {
        let dir = match index {
            UP_BUTTON => Dir::Up,
            DOWN_BUTTON => Dir::Down,
            _ => return,
        };
        let mut queue = self.events.lock().unwrap();
        queue.extend(events.iter().map(|e| (dir, *e)));
        drop(queue);
        self.wake.notify();
    }

    fn pop(&self) -> Option<(Dir, SwitchEvent)> {
        self.events.lock().unwrap().pop_front()
    }
}

/// Sends each rocker act to every device bound to the Rocker. Never returns.
pub async fn run<C: Crypto>(
    matter: &Matter<'_>,
    crypto: &C,
    bindings: &Bindings<MAX_BINDINGS>,
    queue: &RockerQueue,
    controller: &crate::controller::Controller,
) {
    loop {
        queue.wake.wait().await;
        while let Some((dir, event)) = queue.pop() {
            let Some(act) = act_for(dir, event) else {
                continue;
            };
            let mut sent = 0;
            // Bindings a controller wrote, then the devices the bridge paired itself.
            let all = (0..bindings.len())
                .filter_map(|i| bindings.get(i))
                .filter(|b| b.local_endpoint == ROCKER_ENDPOINT)
                .chain(controller.bindings());
            for binding in all {
                match send_with_timeout(matter, crypto, &binding, act).await {
                    Ok(true) => sent += 1,
                    Ok(false) => {}
                    Err(e) => log::warn!("rocker: {act:?} to {}: {e:?}", describe(&binding)),
                }
            }
            log::info!("rocker: {act:?} sent to {sent} device(s)");
        }
    }
}

fn describe(binding: &Binding) -> String {
    match (binding.node, binding.endpoint, binding.group) {
        (Some(node), Some(ep), _) => format!("node {node:016X} endpoint {ep}"),
        (_, _, Some(group)) => format!("group {group:04X}"),
        _ => "an incomplete binding".to_string(),
    }
}

async fn send_with_timeout<C: Crypto>(
    matter: &Matter<'_>,
    crypto: &C,
    binding: &Binding,
    act: Act,
) -> Result<bool, Error> {
    futures_lite::future::or(send(matter, crypto, binding, act), async {
        async_io::Timer::after(SEND_TIMEOUT).await;
        Err(rs_matter::error::ErrorCode::RxTimeout.into())
    })
    .await
}

/// Sends one act to one bound device. `Ok(false)`: the binding is not one the rocker uses.
pub(crate) async fn send<C: Crypto>(
    matter: &Matter<'_>,
    crypto: &C,
    binding: &Binding,
    act: Act,
) -> Result<bool, Error> {
    let Some(target) = target_for(binding.cluster) else {
        return Ok(false);
    };
    if binding.group.is_some() {
        // Group messages need persisted group counters; not supported yet.
        log::warn!(
            "rocker: {} is a group binding: not supported yet",
            describe(binding)
        );
        return Ok(false);
    }
    let (Some(node), Some(ep)) = (binding.node, binding.endpoint) else {
        return Ok(false);
    };
    let fab = binding.fab_idx;
    // Each command opens an exchange on the CASE session to the device, which
    // `Exchange::initiate` sets up first (over mDNS) when there is none.
    let exchange = || Exchange::initiate(matter, &crypto, fab, node);
    let none = OptionsBitmap::empty;
    match (target, act) {
        (Target::Level, Act::Step(dir)) => {
            let mode = match dir {
                Dir::Up => StepModeEnum::Up,
                Dir::Down => StepModeEnum::Down,
            };
            exchange()
                .await?
                .level_control()
                .step_with_on_off(ep, |b| {
                    b.step_mode(mode)?
                        .step_size(LEVEL_STEP)?
                        .transition_time(Nullable::some(3))?
                        .options_mask(none())?
                        .options_override(none())?
                        .end()
                })
                .await?
        }
        (Target::Level, Act::Move(dir)) => {
            let mode = match dir {
                Dir::Up => MoveModeEnum::Up,
                Dir::Down => MoveModeEnum::Down,
            };
            exchange()
                .await?
                .level_control()
                .move_with_on_off(ep, |b| {
                    b.move_mode(mode)?
                        .rate(Nullable::some(LEVEL_RATE))?
                        .options_mask(none())?
                        .options_override(none())?
                        .end()
                })
                .await?
        }
        (Target::Level, Act::Stop) => {
            exchange()
                .await?
                .level_control()
                .stop_with_on_off(ep, |b| {
                    b.options_mask(none())?.options_override(none())?.end()
                })
                .await?
        }
        (Target::Covering, Act::Step(dir)) => {
            let now = exchange()
                .await?
                .window_covering()
                .current_position_lift_percent_100_ths_read(ep)
                .await
                .ok()
                .and_then(|n| n.into_option());
            let to = lift_step(now, dir);
            exchange()
                .await?
                .window_covering()
                .go_to_lift_percentage(ep, |b| b.lift_percent_100_ths_value(to)?.end())
                .await?
        }
        (Target::Covering, Act::Move(Dir::Up)) => {
            exchange().await?.window_covering().up_or_open(ep).await?
        }
        (Target::Covering, Act::Move(Dir::Down)) => {
            exchange()
                .await?
                .window_covering()
                .down_or_close(ep)
                .await?
        }
        (Target::Covering, Act::Stop) => {
            exchange().await?.window_covering().stop_motion(ep).await?
        }
        (Target::OnOff, Act::Step(Dir::Up) | Act::Move(Dir::Up)) => {
            exchange().await?.on_off().on(ep).await?
        }
        (Target::OnOff, Act::Step(Dir::Down) | Act::Move(Dir::Down)) => {
            exchange().await?.on_off().off(ep).await?
        }
        (Target::OnOff, Act::Stop) => return Ok(false),
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taps_step_holds_move_and_stop() {
        assert_eq!(act_for(Dir::Up, SwitchEvent::InitialPress), None);
        assert_eq!(
            act_for(Dir::Up, SwitchEvent::ShortRelease),
            Some(Act::Step(Dir::Up))
        );
        assert_eq!(
            act_for(Dir::Down, SwitchEvent::LongPress),
            Some(Act::Move(Dir::Down))
        );
        assert_eq!(
            act_for(Dir::Down, SwitchEvent::LongRelease),
            Some(Act::Stop)
        );
        assert_eq!(act_for(Dir::Up, SwitchEvent::MultiPressComplete(1)), None);
    }

    #[test]
    fn targets_follow_the_bound_cluster() {
        assert_eq!(target_for(None), Some(Target::Level));
        assert_eq!(target_for(Some(0x0008)), Some(Target::Level));
        assert_eq!(target_for(Some(0x0102)), Some(Target::Covering));
        assert_eq!(target_for(Some(0x0006)), Some(Target::OnOff));
        assert_eq!(target_for(Some(0x0300)), None);
    }

    #[test]
    fn blinds_step_by_ten_percent_within_range() {
        assert_eq!(lift_step(Some(5000), Dir::Up), 4000);
        assert_eq!(lift_step(Some(5000), Dir::Down), 6000);
        assert_eq!(lift_step(Some(500), Dir::Up), 0);
        assert_eq!(lift_step(Some(9500), Dir::Down), 10000);
        assert_eq!(lift_step(None, Dir::Up), 0);
        assert_eq!(lift_step(None, Dir::Down), 10000);
    }

    #[test]
    fn queue_takes_only_the_rocker_buttons() {
        let q = RockerQueue::new();
        q.push(0, &[SwitchEvent::ShortRelease]);
        q.push(UP_BUTTON, &[SwitchEvent::ShortRelease]);
        q.push(DOWN_BUTTON, &[SwitchEvent::LongPress]);
        assert_eq!(q.pop(), Some((Dir::Up, SwitchEvent::ShortRelease)));
        assert_eq!(q.pop(), Some((Dir::Down, SwitchEvent::LongPress)));
        assert_eq!(q.pop(), None);
    }
}
