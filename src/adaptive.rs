//! Automatic share quality: steps down when the sharing computer can't keep up or viewers lose
//! packets, and back up once things stay healthy. Never above what the user picked, and the
//! same for every viewer, since the screen is encoded once. Keeping the sharer's computer
//! healthy matters more than any one viewer's picture.

use crate::sender::Quality;

/// Seconds of trouble before stepping down: long enough to ignore a single hiccup.
const STEP_DOWN_AFTER: u32 = 3;
/// Seconds of health before stepping back up. Doubles each time a step up fails again,
/// so a connection that can't hold a level stops being retried every few seconds.
const FIRST_STEP_UP_AFTER: u32 = 20;
const MAX_STEP_UP_AFTER: u32 = 160;
/// Seconds ignored after each change: a new encoder and its stats need time to settle.
const SETTLE: u32 = 5;
/// Packet loss reported by the worst viewer that counts as a network problem.
const LOSS_LIMIT: f32 = 0.05;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reason {
    /// This computer encodes too slowly.
    Computer,
    /// Packets get lost on the way to viewers.
    Network,
}

impl Reason {
    pub fn label(self) -> &'static str {
        match self {
            Reason::Computer => "PC busy",
            Reason::Network => "network",
        }
    }
}

/// One second of measurements.
pub struct Health {
    pub encoder_struggling: bool,
    /// 0.0..=1.0, the worst among viewers.
    pub viewer_loss: f32,
}

impl Health {
    fn problem(&self) -> Option<Reason> {
        if self.encoder_struggling {
            Some(Reason::Computer)
        } else if self.viewer_loss > LOSS_LIMIT {
            Some(Reason::Network)
        } else {
            None
        }
    }
}

pub struct Adapter {
    ceiling: Quality,
    current: Quality,
    /// Why `current` is below `ceiling`, if it is.
    reason: Option<Reason>,
    bad_seconds: u32,
    good_seconds: u32,
    settle_seconds: u32,
    step_up_after: u32,
    last_step_was_up: bool,
}

impl Adapter {
    pub fn new(ceiling: Quality) -> Adapter {
        Adapter {
            ceiling,
            current: ceiling,
            reason: None,
            bad_seconds: 0,
            good_seconds: 0,
            settle_seconds: 0,
            step_up_after: FIRST_STEP_UP_AFTER,
            last_step_was_up: false,
        }
    }

    /// What the user picked.
    pub fn ceiling(&self) -> Quality {
        self.ceiling
    }

    /// Some while the quality is lowered: the quality in use and why.
    pub fn lowered(&self) -> Option<(Quality, Reason)> {
        self.reason.map(|reason| (self.current, reason))
    }

    /// Call about once a second while sharing. Returns the quality to use when it changes.
    pub fn tick(&mut self, health: &Health) -> Option<Quality> {
        if self.settle_seconds > 0 {
            self.settle_seconds -= 1;
            return None;
        }
        match health.problem() {
            Some(reason) => {
                self.good_seconds = 0;
                self.bad_seconds += 1;
                (self.bad_seconds >= STEP_DOWN_AFTER).then(|| self.step_down(reason)).flatten()
            }
            None => {
                self.bad_seconds = 0;
                if self.current == self.ceiling {
                    return None;
                }
                self.good_seconds += 1;
                (self.good_seconds >= self.step_up_after).then(|| self.step_up()).flatten()
            }
        }
    }

    fn step_down(&mut self, reason: Reason) -> Option<Quality> {
        let lower = self.current.lower()?;
        if self.last_step_was_up {
            self.step_up_after = (self.step_up_after * 2).min(MAX_STEP_UP_AFTER);
        }
        self.last_step_was_up = false;
        self.reason = Some(reason);
        Some(self.change_to(lower))
    }

    /// One step back toward the ceiling, along the same ladder used to come down.
    fn step_up(&mut self) -> Option<Quality> {
        let mut higher = self.ceiling;
        while higher.lower() != Some(self.current) {
            higher = higher.lower()?;
        }
        self.last_step_was_up = true;
        if higher == self.ceiling {
            self.reason = None;
            self.step_up_after = FIRST_STEP_UP_AFTER;
        }
        Some(self.change_to(higher))
    }

    fn change_to(&mut self, quality: Quality) -> Quality {
        self.current = quality;
        self.bad_seconds = 0;
        self.good_seconds = 0;
        self.settle_seconds = SETTLE;
        quality
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEALTHY: Health = Health { encoder_struggling: false, viewer_loss: 0.0 };
    const SLOW_PC: Health = Health { encoder_struggling: true, viewer_loss: 0.0 };
    const LOSSY: Health = Health { encoder_struggling: false, viewer_loss: 0.2 };

    /// Ticks `seconds` times and returns the last change, if any.
    fn run(adapter: &mut Adapter, health: &Health, seconds: u32) -> Option<Quality> {
        (0..seconds).filter_map(|_| adapter.tick(health)).last()
    }

    #[test]
    fn steps_down_after_sustained_trouble_and_ignores_a_hiccup() {
        let mut adapter = Adapter::new(Quality::Motion1080);
        assert_eq!(run(&mut adapter, &SLOW_PC, 2), None);
        assert_eq!(run(&mut adapter, &HEALTHY, 1), None);
        assert_eq!(run(&mut adapter, &SLOW_PC, 3), Some(Quality::Motion720));
        assert_eq!(adapter.lowered(), Some((Quality::Motion720, Reason::Computer)));
    }

    #[test]
    fn waits_for_the_new_quality_to_settle_before_judging_again() {
        let mut adapter = Adapter::new(Quality::Motion1080);
        run(&mut adapter, &LOSSY, STEP_DOWN_AFTER);
        assert_eq!(run(&mut adapter, &LOSSY, SETTLE + STEP_DOWN_AFTER - 1), None);
        assert_eq!(run(&mut adapter, &LOSSY, 1), Some(Quality::Text720));
    }

    #[test]
    fn climbs_back_to_the_ceiling_and_stops_there() {
        let mut adapter = Adapter::new(Quality::Text1080);
        run(&mut adapter, &LOSSY, STEP_DOWN_AFTER);
        assert_eq!(run(&mut adapter, &HEALTHY, SETTLE + FIRST_STEP_UP_AFTER), Some(Quality::Text1080));
        assert_eq!(adapter.lowered(), None);
        assert_eq!(run(&mut adapter, &HEALTHY, 300), None);
    }

    #[test]
    fn a_failed_step_up_waits_twice_as_long_next_time() {
        let mut adapter = Adapter::new(Quality::Text1080);
        run(&mut adapter, &LOSSY, 2 * (SETTLE + STEP_DOWN_AFTER)); // down to Saver480
        run(&mut adapter, &HEALTHY, SETTLE + FIRST_STEP_UP_AFTER); // back up to Text720
        run(&mut adapter, &LOSSY, SETTLE + STEP_DOWN_AFTER); // fails again
        assert_eq!(run(&mut adapter, &HEALTHY, SETTLE + FIRST_STEP_UP_AFTER), None);
        assert_eq!(run(&mut adapter, &HEALTHY, FIRST_STEP_UP_AFTER), Some(Quality::Text720));
    }

    #[test]
    fn stays_at_the_bottom_of_the_ladder() {
        let mut adapter = Adapter::new(Quality::Saver360);
        assert_eq!(run(&mut adapter, &SLOW_PC, 30), None);
    }
}
