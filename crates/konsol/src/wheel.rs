//! How far a program that fills the screen is scrolled.
//!
//! Such programs scroll by themselves and tell nobody, so the turns of the
//! mouse wheel are counted. A turn that changes nothing was at an end.

use std::time::{Duration, Instant};

use crate::app::App;

/// Turns that the bar stands for until the start was found.
const LEAST: u32 = 30;
/// Time for the program to draw.
const SETTLE: Duration = Duration::from_millis(200);
/// Rows that may change without scrolling: a clock, a sign of work.
const NOISE: usize = 2;

/// Time between turns that the bar makes, so that their effect can be seen.
const PACE: Duration = Duration::from_millis(60);
/// Enough turns to find the end after a few that were counted wrong.
const TO_END: i32 = 60;

#[derive(Debug, Default)]
pub struct Wheel {
    /// Turns up from the end.
    up: u32,
    /// The way that is assumed until the start is found.
    guess: u32,
    /// It was scrolled and not seen at the end since.
    away: bool,
    /// Turns from the end to the start, once it was reached.
    top: Option<u32>,
    check: Option<Check>,
}

#[derive(Debug)]
struct Check {
    /// `up` and the screen before the first of several turns.
    from: u32,
    first: String,
    /// The screen before the last one.
    last: String,
    upward: bool,
    at: Instant,
}

fn same(a: &str, b: &str) -> bool {
    let mut b = b.lines();
    let differs = a.lines().filter(|line| Some(*line) != b.next()).count();
    differs + b.count() <= NOISE
}

impl Wheel {
    /// Turns that the whole bar stands for.
    pub fn whole(&self) -> u32 {
        self.top.unwrap_or(self.guess.max(LEAST)).max(1)
    }

    #[cfg(test)]
    pub fn up(&self) -> u32 {
        self.up
    }

    /// Part of the way from the end (0) to the start (1).
    pub fn part(&self) -> f32 {
        (self.up as f32 / self.whole() as f32).min(1.0)
    }

    fn turn(&mut self, upward: bool, screen: String) {
        let from = self.up;
        self.up = if upward {
            self.up + 1
        } else {
            self.up.saturating_sub(1)
        };
        if self.top.is_some_and(|top| self.up > top) {
            self.top = None;
        }
        self.away |= upward;
        if self.up > self.guess.max(LEAST) {
            self.guess = self.up.saturating_mul(3) / 2;
        }
        let before = self.check.take().filter(|c| c.upward == upward);
        let (from, first) = match before {
            Some(c) => (c.from, c.first),
            None => (from, screen.clone()),
        };
        self.check = Some(Check {
            from,
            first,
            last: screen,
            upward,
            at: Instant::now(),
        });
    }

    /// Returns whether the last turn changed nothing.
    fn settle(&mut self, screen: &str) -> bool {
        let Some(check) = self.check.take() else {
            return false;
        };
        if !same(&check.last, screen) {
            return false;
        }
        if !check.upward {
            self.up = 0;
            self.away = false;
        } else {
            if same(&check.first, screen) {
                self.up = check.from;
            }
            self.top = Some(self.up);
        }
        true
    }
}

/// Turns that the scrollbar still has to make; up is negative.
#[derive(Debug, Default)]
pub(crate) struct Turns {
    left: i32,
    last: Option<Instant>,
}

impl App {
    /// The wheel is about to turn over the program in front.
    pub(crate) fn count_wheel(&mut self, upward: bool) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        if let Some(handle) = &tab.terminal.handle {
            let screen = handle.with_screen(|s| s.alternate_screen().then(|| s.contents()));
            if let Some(screen) = screen {
                tab.terminal.wheel.turn(upward, screen);
            }
        }
    }

    pub(crate) fn turn_wheel(&mut self, steps: i32) {
        self.turns.left = steps.clamp(-500, 500);
        self.needs_draw = true;
    }

    /// Bring the program to where the grip is, `part` of the way up.
    pub(crate) fn turn_wheel_to(&mut self, part: f32, whole: u32) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let wheel = &tab.terminal.wheel;
        let steps = wheel.up as i32 - (part * whole as f32).round() as i32;
        let steps = if part == 0.0 && wheel.away {
            steps.max(0) + TO_END
        } else {
            steps
        };
        self.turn_wheel(steps);
    }

    pub(crate) fn wheel_turning(&self) -> bool {
        self.turns.left != 0
    }

    /// Make some of the turns that are left, or one if the grip is `held`.
    pub(crate) fn make_turns(&mut self, held: i32) {
        if self.turns.last.is_some_and(|t| t.elapsed() < PACE) {
            return;
        }
        self.turns.last = Some(Instant::now());
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let screen = tab
            .terminal
            .handle
            .as_ref()
            .map(|h| h.with_screen(|s| s.contents()));
        let way = if self.turns.left == 0 {
            held
        } else {
            self.turns.left
        };
        let same_way = tab
            .terminal
            .wheel
            .check
            .as_ref()
            .is_some_and(|c| c.upward == (way < 0));
        if tab.terminal.wheel.settle(&screen.unwrap_or_default()) && same_way {
            // At an end.
            self.turns.left = 0;
            return;
        }
        let count = way.abs().div_euclid(2).max(1);
        for _ in 0..count {
            self.wheel_event(way < 0);
        }
        if self.turns.left != 0 {
            self.turns.left -= count * way.signum();
        }
    }

    /// Look what the last turn of the wheel did.
    pub(crate) fn settle_wheel(&mut self) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let wheel = &mut tab.terminal.wheel;
        let idle = wheel.up == 0 && wheel.top.is_none() && wheel.check.is_none();
        let waits = wheel
            .check
            .as_ref()
            .is_some_and(|c| c.at.elapsed() < SETTLE);
        if idle || waits {
            return;
        }
        let Some(handle) = &tab.terminal.handle else {
            return;
        };
        let before = wheel.part();
        match handle.with_screen(|s| s.alternate_screen().then(|| s.contents())) {
            Some(screen) => {
                wheel.settle(&screen);
            }
            None => *wheel = Wheel::default(),
        }
        self.needs_draw |= tab.terminal.wheel.part() != before;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_are_counted_and_the_ends_are_found() {
        let page = |top: u32| -> String { (top..top + 20).map(|n| format!("{n}\n")).collect() };
        let mut wheel = Wheel::default();
        // 10 turns to the start; the program ignores more.
        let mut top = 10u32;
        let mut turn = |wheel: &mut Wheel, upward: bool, times: u32| {
            for _ in 0..times {
                wheel.turn(upward, page(top));
                top = if upward {
                    top.saturating_sub(1)
                } else {
                    (top + 1).min(10)
                };
            }
            wheel.settle(&page(top));
        };
        turn(&mut wheel, true, 0);
        turn(&mut wheel, false, 2);
        assert_eq!((wheel.up, wheel.top), (0, None));
        turn(&mut wheel, true, 4);
        assert_eq!((wheel.up, wheel.top), (4, None));
        assert!(wheel.part() > 0.1 && wheel.part() < 0.2);
        turn(&mut wheel, true, 6);
        turn(&mut wheel, true, 3);
        assert_eq!((wheel.up, wheel.top), (10, Some(10)));
        assert_eq!(wheel.part(), 1.0);
        turn(&mut wheel, false, 5);
        assert_eq!(wheel.part(), 0.5);
        turn(&mut wheel, false, 9);
        assert_eq!(wheel.part(), 0.0);
        // A changing clock is not scrolling.
        assert!(same("a\nb\n12:01", "a\nb\n12:02"));
        assert!(!same(&page(1), &page(2)));
    }
}
