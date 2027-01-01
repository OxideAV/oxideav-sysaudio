//! Complete one callback's buffer before asking for more audio.

use std::sync::atomic::{AtomicBool, Ordering};

pub(super) enum Write {
    Accepted(usize),
    Retry,
    Failed,
}

/// Units are frames for ALSA and bytes for OSS. Even an unaligned byte
/// count must advance the cursor exactly once on a short OSS write.
pub(super) fn submit(
    length: usize,
    stop: &AtomicBool,
    mut write: impl FnMut(usize) -> Write,
) -> bool {
    let mut offset = 0;
    while offset < length && !stop.load(Ordering::Relaxed) {
        match write(offset) {
            Write::Accepted(n) if n > 0 && n <= length - offset => offset += n,
            Write::Retry => continue,
            _ => return false,
        }
    }
    offset == length
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_progress_survives_recovery() {
        let mut actions = [
            Write::Accepted(3),
            Write::Retry,
            Write::Accepted(1),
            Write::Accepted(4),
        ]
        .into_iter();
        let mut offsets = vec![];
        assert!(submit(8, &AtomicBool::new(false), |offset| {
            offsets.push(offset);
            actions.next().unwrap()
        }));
        assert_eq!(offsets, [0, 3, 3, 4]);
    }

    #[test]
    fn zero_progress_failure_and_stop_terminate_a_period() {
        for result in [Write::Failed, Write::Accepted(0), Write::Accepted(4)] {
            let mut actions = [Write::Accepted(1), result].into_iter();
            assert!(!submit(4, &AtomicBool::new(false), |_| actions
                .next()
                .unwrap()));
        }
        let stop = AtomicBool::new(false);
        assert!(!submit(8, &stop, |_| {
            stop.store(true, Ordering::Relaxed);
            Write::Retry
        }));
        assert!(!submit(8, &stop, |_| panic!("stopped")));
    }
}
