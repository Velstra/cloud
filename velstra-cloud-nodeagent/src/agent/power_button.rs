//! When to press the power button of a guest that a cold move has to stop.
//!
//! The button is a request. A guest that is starting does not hear it, one that
//! is winding down needs a while, and some never answer. So it is pressed again
//! now and then, but not on every pass, and after the migration's timeout the
//! guest is taken down.

/// How long a guest has before the button is pressed again.
const PRESS_AGAIN_AFTER_MS: u64 = 30_000;

/// What a button was pressed for. Another migration, or a guest that was started
/// again, has not been asked yet, whatever its name is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AskedOf {
    /// The uid of the migration.
    pub migration: String,
    /// The process of the guest.
    pub pid: Option<u32>,
}

/// That a guest was asked, and when. In milliseconds since the epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Asked {
    of: AskedOf,
    first: u64,
    last: u64,
}

impl Asked {
    /// Whether it was asked for this migration, by its uid.
    pub(super) fn is_for(&self, migration: &str) -> bool {
        self.of.migration == migration
    }

    /// Whether it has had all the time there is to stop by itself.
    pub(super) fn is_time_up(&self, timeout_s: u32, now: u64) -> bool {
        now.saturating_sub(self.first) >= u64::from(timeout_s) * 1000
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Press,
    Wait,
    TakeDown,
}

/// What to do now, for a guest that is still running.
pub(super) fn next(asked: Option<&Asked>, of: &AskedOf, timeout_s: u32, now: u64) -> Step {
    let Some(asked) = asked.filter(|asked| asked.of == *of) else {
        return Step::Press;
    };
    if asked.is_time_up(timeout_s, now) {
        Step::TakeDown
    } else if now.saturating_sub(asked.last) >= PRESS_AGAIN_AFTER_MS {
        Step::Press
    } else {
        Step::Wait
    }
}

/// What to remember once the button was pressed.
pub(super) fn pressed(asked: Option<&Asked>, of: AskedOf, now: u64) -> Asked {
    let first = asked
        .filter(|asked| asked.of == of)
        .map_or(now, |asked| asked.first);
    Asked {
        of,
        first,
        last: now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(migration: &str, pid: u32) -> AskedOf {
        AskedOf {
            migration: migration.into(),
            pid: Some(pid),
        }
    }

    #[test]
    fn the_button_is_pressed_again_until_the_time_is_up() {
        let guest = of("m1", 7);
        let step = |asked: Option<&Asked>, s: u64| next(asked, &guest, 100, s * 1000);
        assert_eq!(step(None, 1000), Step::Press);
        let once = pressed(None, guest.clone(), 1_000_000);
        assert_eq!(step(Some(&once), 1029), Step::Wait);
        assert_eq!(step(Some(&once), 1030), Step::Press);
        // The time runs from the first press.
        let twice = pressed(Some(&once), guest.clone(), 1_030_000);
        assert_eq!(step(Some(&twice), 1059), Step::Wait);
        assert_eq!(step(Some(&twice), 1100), Step::TakeDown);
    }

    #[test]
    fn a_guest_is_not_taken_down_for_what_another_one_was_asked() {
        let asked = pressed(None, of("m1", 7), 0);
        for other in [of("m2", 7), of("m1", 8)] {
            assert_eq!(next(Some(&asked), &other, 100, 900_000), Step::Press);
            let again = pressed(Some(&asked), other.clone(), 900_000);
            assert_eq!(next(Some(&again), &other, 100, 901_000), Step::Wait);
        }
    }
}
