//! The steady cadence of a desktop video stream; see [`FrameClock`].
use std::time::{Duration, Instant};

/// How long the screen must stay still before the clock stops repeating its last picture. It
/// bridges the gaps of a 24 fps video and a game's slow frames, and is well short of a blinking
/// caret's half period, so a still desktop does not keep the stream at its full rate.
const IDLE_AFTER: Duration = Duration::from_millis(200);

/// Key frame requests within this long of the last requested key frame are served by that one.
const KEY_REQUEST_SPACING: Duration = Duration::from_millis(500);

/// Paces a desktop video stream at its frame rate. The screen updates whenever its content
/// changes: a video or a game updates unevenly and rarely in step with the stream, and a monitor
/// faster than the stream updates more often than the stream sends. Sending each update as it
/// comes makes the controller's picture advance in uneven steps. Instead a frame is due every
/// period: the newest picture, or the previous one again when the screen has not changed, which
/// the encoder turns into a frame of a few bytes. Once the screen has been still for
/// [`IDLE_AFTER`] the clock stops, and the next change restarts it at once.
pub(crate) struct FrameClock {
    period: Duration,
    /// Forced key frames at least this often, for a controller that joins or loses frames.
    key_interval: Duration,
    /// When the next frame is due; `None` while the screen is still.
    next: Option<Instant>,
    /// When the picture last changed; `None` before the first picture.
    changed_at: Option<Instant>,
    /// The picture changed since the last frame sent.
    fresh: bool,
    key_requested: bool,
    key_at: Instant,
    requested_key_at: Option<Instant>,
}

/// A frame that is due.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FrameSlot {
    /// When the frame was due. Frames stamped with it are evenly spaced.
    pub time: Instant,
    /// The picture changed since the last frame sent; otherwise this frame repeats it.
    pub fresh: bool,
}

impl FrameClock {
    pub fn new(fps: u32, key_interval: Duration, now: Instant) -> Self {
        Self {
            period: period(fps),
            key_interval,
            next: None,
            changed_at: None,
            fresh: false,
            key_requested: false,
            key_at: now,
            requested_key_at: None,
        }
    }

    /// Switches to another frame rate, as after falling back to a slower encoder.
    pub fn set_rate(&mut self, fps: u32) {
        self.period = period(fps);
    }

    /// The picture changed. A running clock sends it in the next frame; a stopped one at once.
    pub fn changed(&mut self, now: Instant) {
        self.fresh = true;
        self.changed_at = Some(now);
        self.next.get_or_insert(now);
    }

    /// Sends the current picture again soon, as the first frame of a new encoder.
    pub fn resend(&mut self, now: Instant) {
        if self.changed_at.is_some() {
            self.changed(now);
        }
    }

    /// The controller asks for a key frame. A still screen sends its picture again as one.
    pub fn request_key(&mut self, now: Instant) {
        self.key_requested = true;
        if self.changed_at.is_some() {
            self.next.get_or_insert(now);
        }
    }

    /// When the next frame is due; `None` while the screen is still.
    pub fn deadline(&self) -> Option<Instant> {
        self.next
    }

    /// The frame due by `now`, if one is. Either [`send`](Self::send) or
    /// [`skip`](Self::skip) it.
    pub fn due(&mut self, now: Instant) -> Option<FrameSlot> {
        let time = self.next.filter(|&next| next <= now)?;
        let still = self
            .changed_at
            .is_none_or(|at| now.duration_since(at) >= IDLE_AFTER);
        if !self.fresh && !self.key_requested && still {
            self.next = None;
            return None;
        }
        Some(FrameSlot {
            time,
            fresh: self.fresh,
        })
    }

    /// The frame due is not sent: the encoder or the link is behind. A fresh picture waits for
    /// the next frame.
    pub fn skip(&mut self, now: Instant) {
        self.advance(now);
    }

    /// The frame due is sent. Returns whether it must be a key frame.
    pub fn send(&mut self, now: Instant) -> bool {
        self.fresh = false;
        let requested = std::mem::take(&mut self.key_requested)
            && self
                .requested_key_at
                .is_none_or(|at| now.duration_since(at) >= KEY_REQUEST_SPACING);
        if requested {
            self.requested_key_at = Some(now);
        }
        let key = requested || now.duration_since(self.key_at) >= self.key_interval;
        if key {
            self.key_at = now;
        }
        self.advance(now);
        key
    }

    fn advance(&mut self, now: Instant) {
        let Some(due) = self.next else {
            return;
        };
        let mut next = due + self.period;
        // After a stall the missed frames are dropped, not sent in a burst, and the cadence holds.
        if next <= now {
            let missed = now.duration_since(next).as_nanos() / self.period.as_nanos() + 1;
            next += self.period * u32::try_from(missed).unwrap_or(u32::MAX);
        }
        self.next = Some(next);
    }
}

fn period(fps: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: Duration = Duration::from_secs(10);

    fn us(start: Instant, micros: u64) -> Instant {
        start + Duration::from_micros(micros)
    }

    /// Drives the clock with screen updates at `updates` (in µs) until `until`, waking at every
    /// deadline as the encoder loop does, and returns when each frame sent was due.
    fn run(clock: &mut FrameClock, start: Instant, updates: &[u64], until: u64) -> Vec<Duration> {
        let mut pending = updates.iter().map(|&update| us(start, update)).peekable();
        let mut sent = Vec::new();
        loop {
            let now = match (clock.deadline(), pending.peek()) {
                (Some(deadline), Some(&update)) => deadline.min(update),
                (Some(deadline), None) => deadline,
                (None, Some(&update)) => update,
                (None, None) => break,
            };
            if now > us(start, until) {
                break;
            }
            while pending.next_if(|&update| update <= now).is_some() {
                clock.changed(now);
            }
            if let Some(slot) = clock.due(now) {
                sent.push(slot.time.duration_since(start));
                clock.send(now);
            }
        }
        sent
    }

    #[test]
    fn sends_evenly_spaced_frames_from_an_uneven_or_faster_screen() {
        let start = Instant::now();
        // A 165 Hz monitor for a second, then a 30 fps video whose frames arrive with jitter.
        let fast = (0..165).map(|index| index * 1_000_000 / 165);
        let video = (0..30).map(|index| 1_000_000 + index * 33_300 + index % 3 * 4_000);
        let updates: Vec<u64> = fast.chain(video).collect();
        let mut clock = FrameClock::new(120, KEYS, start);
        let sent = run(&mut clock, start, &updates, 2_000_000);
        assert!(
            sent.windows(2).all(|pair| pair[1] - pair[0] == period(120)),
            "uneven frames {sent:?}"
        );
        // The clock runs through the gaps between video frames: 120 frames every second.
        assert_eq!(sent.len(), 241);
    }

    #[test]
    fn stops_on_a_still_screen_and_restarts_at_the_next_change() {
        let start = Instant::now();
        let mut clock = FrameClock::new(60, KEYS, start);
        assert_eq!(clock.deadline(), None);
        let sent = run(&mut clock, start, &[5_000, 1_000_000], 1_500_000);
        // A change is sent at once and repeated for 200 ms; then nothing until the next one.
        assert_eq!(sent[0], Duration::from_millis(5));
        let repeats = sent
            .iter()
            .take_while(|&&time| time < Duration::from_secs(1))
            .count();
        assert_eq!(repeats, 13);
        assert_eq!(sent[repeats], Duration::from_secs(1));
        assert_eq!(sent.len(), 26);
        assert_eq!(clock.deadline(), None);
    }

    #[test]
    fn a_skipped_frame_keeps_its_picture_and_a_stall_keeps_the_cadence() {
        let start = Instant::now();
        let mut clock = FrameClock::new(100, KEYS, start);
        clock.changed(start);
        assert!(clock.due(start).unwrap().fresh);
        clock.skip(start);
        assert_eq!(clock.due(us(start, 9_900)), None);
        let slot = clock.due(us(start, 10_500)).unwrap();
        assert_eq!(
            slot,
            FrameSlot {
                time: us(start, 10_000),
                fresh: true
            }
        );
        // Thirty-five milliseconds late: the three missed frames are not made up.
        clock.send(us(start, 45_000));
        assert_eq!(clock.deadline(), Some(us(start, 50_000)));
        assert!(!clock.due(us(start, 50_000)).unwrap().fresh);
    }

    #[test]
    fn spaces_requested_key_frames_and_forces_periodic_ones() {
        let start = Instant::now();
        let mut clock = FrameClock::new(100, Duration::from_secs(2), start);
        clock.request_key(start);
        // Nothing to send before the first picture.
        assert_eq!(clock.deadline(), None);
        clock.changed(us(start, 10_000));
        assert!(clock.due(us(start, 10_000)).is_some());
        assert!(clock.send(us(start, 10_000)));
        assert!(!clock.send(us(start, 20_000)));
        // A request within half a second of the last is served by it.
        clock.request_key(us(start, 30_000));
        assert!(!clock.send(us(start, 30_000)));
        clock.request_key(us(start, 600_000));
        assert!(clock.send(us(start, 600_000)));
        assert!(!clock.send(us(start, 2_590_000)));
        assert!(clock.send(us(start, 2_600_000)));
    }

    #[test]
    fn a_key_request_on_a_still_screen_resends_the_picture() {
        let start = Instant::now();
        let mut clock = FrameClock::new(60, KEYS, start);
        clock.changed(start);
        clock.due(start).unwrap();
        clock.send(start);
        assert_eq!(clock.due(us(start, 500_000)), None);
        assert_eq!(clock.deadline(), None);
        clock.request_key(us(start, 800_000));
        let slot = clock.due(us(start, 800_000)).unwrap();
        assert!(!slot.fresh);
        assert!(clock.send(us(start, 800_000)));
        assert_eq!(clock.due(us(start, 820_000)), None);
        // A slower encoder takes over: it sends the picture again at once, then at its own rate.
        clock.set_rate(30);
        clock.resend(us(start, 900_000));
        assert!(clock.due(us(start, 900_000)).unwrap().fresh);
        clock.send(us(start, 900_000));
        assert_eq!(clock.deadline(), Some(us(start, 900_000) + period(30)));
    }
}
