//! Esc stops, denies or quits only when pressed three times quickly, so that
//! a stray press does nothing.

use std::time::{Duration, Instant};

/// Longest pause between two presses that belong together.
const QUICK: Duration = Duration::from_millis(500);

/// What three presses would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Stop,
    Deny,
    Quit,
}

#[derive(Debug, Default)]
pub struct TripleEsc {
    last: Option<(Instant, Target)>,
    count: u32,
    /// It has fired; presses do nothing until a pause, so that one press too
    /// many to stop the model does not start to quit.
    fired: bool,
}

impl TripleEsc {
    /// Another key was pressed: start over.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Esc was pressed. True if it is the third of three quick ones that all
    /// meant the same: the model finishing between them must not turn "stop"
    /// into "quit".
    pub fn press(&mut self, now: Instant, target: Target) -> bool {
        match self.last {
            Some((t, _)) if now.duration_since(t) > QUICK => self.reset(),
            Some((_, before)) if before != target => self.count = 0,
            _ => {}
        }
        self.last = Some((now, target));
        if self.fired {
            return false;
        }
        self.count += 1;
        self.fired = self.count >= 3;
        self.fired
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Target::*;

    /// Presses at these milliseconds; which of them fired.
    fn fired(presses: &[(u64, Target)]) -> Vec<bool> {
        let (start, mut esc) = (Instant::now(), TripleEsc::default());
        let at = |ms| start + Duration::from_millis(ms);
        presses
            .iter()
            .map(|&(ms, t)| esc.press(at(ms), t))
            .collect()
    }

    #[test]
    fn three_quick_presses_fire_once() {
        let quick: Vec<_> = (0..9).map(|i| (i * 150, Stop)).collect();
        let mut want = vec![false; 9];
        want[2] = true;
        assert_eq!(fired(&quick), want);
    }

    #[test]
    fn slow_presses_do_nothing() {
        assert_eq!(fired(&[(0, Quit), (200, Quit), (800, Quit)]), [false; 3]);
    }

    #[test]
    fn works_again_after_a_pause() {
        let p = [0, 100, 200, 900, 1000, 1100].map(|ms| (ms, Stop));
        assert_eq!(fired(&p), [false, false, true, false, false, true]);
    }

    #[test]
    fn stop_does_not_become_quit() {
        let p = [(0, Stop), (100, Stop), (200, Quit), (300, Quit)];
        assert_eq!(fired(&p), [false; 4]);
        let p = [
            (0, Stop),
            (100, Stop),
            (200, Stop),
            (300, Quit),
            (400, Quit),
            (500, Quit),
        ];
        assert_eq!(fired(&p), [false, false, true, false, false, false]);
    }

    #[test]
    fn another_key_starts_over() {
        let (now, mut esc) = (Instant::now(), TripleEsc::default());
        assert!(!esc.press(now, Quit) && !esc.press(now, Quit));
        esc.reset();
        assert!(!esc.press(now, Quit));
    }
}
