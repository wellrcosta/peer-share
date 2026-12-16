//! Automatic share quality: steps down when the sharing computer can't keep up or viewers lose
//! packets, and back up once things stay healthy. Never above what the user picked, and the
//! same for every viewer, since the screen is encoded once. Keeping the sharer's computer
//! healthy matters more than any one viewer's picture.

use crate::sender::Quality;

/// Seconds of trouble before stepping down: long enough to ignore a single hiccup.
const STEP_DOWN_AFTER: u32 = 3;
/// Seconds of health before stepping back up. Doubles each time a step up fails right away,
/// so a level that can't be held stops being retried every few seconds.
const FIRST_STEP_UP_AFTER: u32 = 10;
const MAX_STEP_UP_AFTER: u32 = 60;
/// A step up that lasts this many seconds worked: later trouble is new (the next battle in a
/// game, say) and doesn't slow down the way back up.
const STEP_UP_HELD_AFTER: u32 = 15;
/// Healthy seconds one bad second takes away. Not all of them: short spikes are normal in games
/// and would otherwise keep the quality down forever.
const BAD_SECOND_COST: u32 = 3;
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
    /// Since the last step up, until it has held or failed.
    seconds_since_step_up: Option<u32>,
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
            seconds_since_step_up: None,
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
        self.track_step_up();
        if self.settle_seconds > 0 {
            self.settle_seconds -= 1;
            return None;
        }
        match health.problem() {
            Some(reason) => {
                self.good_seconds = self.good_seconds.saturating_sub(BAD_SECOND_COST);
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

    /// Forgets earlier failed attempts once a step up has held.
    fn track_step_up(&mut self) {
        let Some(seconds) = &mut self.seconds_since_step_up else { return };
        *seconds += 1;
        if *seconds >= STEP_UP_HELD_AFTER {
            self.seconds_since_step_up = None;
            self.step_up_after = FIRST_STEP_UP_AFTER;
        }
    }

    fn step_down(&mut self, reason: Reason) -> Option<Quality> {
        let lower = self.current.lower()?;
        if self.seconds_since_step_up.take().is_some() {
            self.step_up_after = (self.step_up_after * 2).min(MAX_STEP_UP_AFTER);
        }
        self.reason = Some(reason);
        Some(self.change_to(lower))
    }

    /// One step back toward the ceiling, along the same ladder used to come down.
    fn step_up(&mut self) -> Option<Quality> {
        let mut higher = self.ceiling;
        while higher.lower() != Some(self.current) {
            higher = higher.lower()?;
        }
        self.seconds_since_step_up = Some(0);
        if higher == self.ceiling {
            self.reason = None;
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
    fn short_spikes_only_delay_the_way_back_up() {
        let mut adapter = Adapter::new(Quality::Motion1080);
        run(&mut adapter, &SLOW_PC, 40);
        assert_eq!(adapter.lowered(), Some((Quality::Saver360, Reason::Computer)));
        for _ in 0..12 {
            run(&mut adapter, &HEALTHY, 9);
            run(&mut adapter, &SLOW_PC, 1);
        }
        assert_eq!(adapter.lowered(), None);
    }

    #[test]
    fn every_calm_after_a_battle_recovers_in_about_a_minute() {
        let mut adapter = Adapter::new(Quality::Motion1080);
        for _ in 0..5 {
            run(&mut adapter, &SLOW_PC, 60);
            assert_eq!(adapter.lowered(), Some((Quality::Saver360, Reason::Computer)));
            run(&mut adapter, &HEALTHY, 70);
            assert_eq!(adapter.lowered(), None);
        }
    }

    #[test]
    fn a_ceiling_that_never_holds_is_retried_less_and_less() {
        let mut adapter = Adapter::new(Quality::Motion1080);
        run(&mut adapter, &SLOW_PC, STEP_DOWN_AFTER);
        for wait in [10, 20, 40, 60, 60] {
            assert_eq!(run(&mut adapter, &HEALTHY, SETTLE + wait - 1), None);
            assert_eq!(run(&mut adapter, &HEALTHY, 1), Some(Quality::Motion1080));
            assert_eq!(run(&mut adapter, &SLOW_PC, SETTLE + STEP_DOWN_AFTER), Some(Quality::Motion720));
        }
    }

    #[test]
    fn stays_at_the_bottom_of_the_ladder() {
        let mut adapter = Adapter::new(Quality::Saver360);
        assert_eq!(run(&mut adapter, &SLOW_PC, 30), None);
    }
}
