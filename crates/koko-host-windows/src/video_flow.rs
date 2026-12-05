//! Flow control for a video stream whose controller acknowledges frames: the macOS host's
//! `VideoFlow` (apps/koko-macos/VideoStream.swift), kept step for step so that both hosts treat a
//! link alike. See "视频反馈与流控" in docs/architecture.md.
use std::{collections::VecDeque, time::Instant};

/// The host's side of a video stream with feedback. The controller acknowledges every frame it
/// receives, which tells the host how many frames are still on their way and how long a frame
/// takes to arrive. A frame is only sent while few enough are unacknowledged to cover one round
/// trip, so frames never pile up in the pipe, QUIC or the controller and the picture stays
/// current even when the link slows. Delay growing beyond the quietest round trip means a queue
/// is forming, so the bitrate goes down; it climbs back while the link stays quiet.
pub struct VideoFlow {
    /// Times are seconds since `origin`, as in the macOS host.
    origin: Instant,
    interval: f64,
    max_bitrate: u32,
    bitrate: u32,
    unacknowledged: VecDeque<(u32, f64)>,
    next_sequence: u32,
    started_at: Option<f64>,
    acknowledged: bool,
    fastest: f64,
    fastest_at: f64,
    queueing: f64,
    adjusted_at: f64,
    held_frames: usize,
    congested_checks: u32,
    congested_at: f64,
    raised_at: f64,
    sent_at: f64,
    /// The highest bitrate the link has carried for three seconds without congestion. A single
    /// congestion episode does not lower it, because a busy moment on a LAN looks the same; a
    /// second one within ten seconds shows a real limit, and it follows the bitrate down.
    stable_bitrate: u32,
    stable_congested_at: f64,
    bitrate_changed: bool,
}

impl VideoFlow {
    pub fn new(fps: u32, bitrate: u32, now: Instant) -> Self {
        Self {
            origin: now,
            interval: 1.0 / f64::from(fps.max(1)),
            max_bitrate: bitrate,
            bitrate,
            unacknowledged: VecDeque::new(),
            next_sequence: 0,
            started_at: None,
            acknowledged: false,
            fastest: f64::INFINITY,
            fastest_at: f64::NEG_INFINITY,
            queueing: 0.0,
            adjusted_at: f64::NEG_INFINITY,
            held_frames: 0,
            congested_checks: 0,
            congested_at: f64::NEG_INFINITY,
            raised_at: f64::NEG_INFINITY,
            sent_at: f64::NEG_INFINITY,
            stable_bitrate: bitrate,
            stable_congested_at: f64::NEG_INFINITY,
            bitrate_changed: false,
        }
    }

    /// Starts over at another frame rate and bitrate, as after the host falls back to a slower
    /// encoder, keeping the sequence numbers and what the link has shown so far.
    pub fn restart(&mut self, fps: u32, bitrate: u32) {
        *self = Self {
            unacknowledged: std::mem::take(&mut self.unacknowledged),
            next_sequence: self.next_sequence,
            started_at: self.started_at,
            acknowledged: self.acknowledged,
            fastest: self.fastest,
            fastest_at: self.fastest_at,
            ..Self::new(fps, bitrate, self.origin)
        };
    }

    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    /// The lowest bitrate congestion may push the stream to.
    pub fn minimum_bitrate(&self) -> u32 {
        self.max_bitrate.min(500_000)
    }

    /// Frames allowed on their way: one round trip plus two frame intervals, plus one frame.
    pub fn window(&self) -> usize {
        let round_trip = if self.fastest.is_finite() {
            self.fastest
        } else {
            0.05
        };
        (((round_trip + 2.0 * self.interval) / self.interval).ceil() as usize + 1).max(2)
    }

    /// Whether to send a frame that is due now. `encoding` frames are already on their way
    /// through the encoder. Only a refused `fresh` frame counts as held back: the Windows host
    /// also repeats an unchanged picture to keep its cadence, which the macOS host never sends.
    /// A controller that never acknowledges within two seconds is treated as one without
    /// feedback and is never held back.
    pub fn admits(&mut self, now: Instant, encoding: usize, fresh: bool) -> bool {
        let now = self.seconds(now);
        // A still screen sends almost nothing, so nothing could show the link recovering. The
        // first frame after a quiet second returns to the bitrate the link has proven it carries:
        // the full bitrate after a one-off slowdown, the measured limit on a constrained link.
        if now - self.sent_at > 1.0
            && now - self.congested_at > 1.0
            && self.bitrate < self.stable_bitrate
        {
            self.set_bitrate(self.stable_bitrate);
        }
        if !self.acknowledged && self.started_at.is_some_and(|started| now - started > 2.0) {
            return true;
        }
        if self.unacknowledged.len() + encoding < self.window() {
            return true;
        }
        if fresh {
            self.held_frames += 1;
        }
        false
    }

    /// Records a frame about to be sent and returns its sequence number.
    pub fn send(&mut self, now: Instant) -> u32 {
        let now = self.seconds(now);
        self.started_at.get_or_insert(now);
        self.sent_at = now;
        let sequence = self.next_sequence;
        self.next_sequence = sequence.wrapping_add(1);
        self.unacknowledged.push_back((sequence, now));
        sequence
    }

    /// The controller received every frame up to `sequence`; the acknowledgement arrived at `now`.
    pub fn acknowledge(&mut self, sequence: u32, now: Instant) {
        let now = self.seconds(now);
        // Sequence numbers wrap; anything up to 2^31 behind the acknowledged one is covered.
        let Some(index) = self
            .unacknowledged
            .iter()
            .rposition(|&(sent, _)| sequence.wrapping_sub(sent) < 1 << 31)
        else {
            return;
        };
        self.acknowledged = true;
        let delay = now - self.unacknowledged[index].1;
        self.unacknowledged.drain(..=index);
        if delay < self.fastest || now - self.fastest_at > 10.0 {
            self.fastest = delay;
            self.fastest_at = now;
        }
        self.queueing += ((delay - self.fastest).max(0.0) - self.queueing) * 0.2;
        if now - self.adjusted_at < 0.25 {
            return;
        }
        self.adjusted_at = now;
        // One large frame or a busy moment is not congestion: it takes half a second of frames
        // arriving late, or several held back, before the bitrate goes down.
        let congested = self.held_frames >= 3 || self.queueing > (3.0 * self.interval).max(0.03);
        let severe = self.queueing > 0.10 || self.held_frames > self.window();
        self.held_frames = 0;
        self.congested_checks = if congested {
            self.congested_checks + 1
        } else {
            0
        };
        if self.congested_checks >= 2 {
            let factor = if severe { 0.65 } else { 0.85 };
            let lowered = self
                .minimum_bitrate()
                .max((f64::from(self.bitrate) * factor) as u32);
            if self.bitrate <= self.stable_bitrate {
                if now - self.stable_congested_at <= 10.0 {
                    self.stable_bitrate = lowered;
                }
                self.stable_congested_at = now;
            }
            self.set_bitrate(lowered);
            self.congested_at = now;
            self.congested_checks = 0;
        } else if !congested {
            if now - self.congested_at >= 3.0 {
                self.stable_bitrate = self.stable_bitrate.max(self.bitrate);
            }
            if now - self.congested_at >= 1.0
                && now - self.raised_at >= 0.5
                && self.bitrate < self.max_bitrate
            {
                // Back up to the proven bitrate quickly; probe above it gently.
                let raised = if self.bitrate < self.stable_bitrate {
                    self.stable_bitrate
                        .min((f64::from(self.bitrate) * 1.5) as u32)
                } else {
                    self.max_bitrate
                        .min((f64::from(self.bitrate) * 1.15) as u32)
                };
                self.set_bitrate(raised);
                self.raised_at = now;
            }
        }
    }

    /// A new bitrate for the encoder, once per change.
    pub fn take_bitrate_change(&mut self) -> Option<u32> {
        std::mem::take(&mut self.bitrate_changed).then_some(self.bitrate)
    }

    fn set_bitrate(&mut self, value: u32) {
        if value != self.bitrate {
            self.bitrate = value;
            self.bitrate_changed = true;
        }
    }

    fn seconds(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.origin).as_secs_f64()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const BITRATE: u32 = 20_000_000;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    /// A reliable link: frames arrive in order, each `delay` ms after it is sent at the
    /// earliest, and the controller acknowledges every one.
    struct Link {
        flow: VideoFlow,
        start: Instant,
        on_the_way: VecDeque<(u32, u64)>,
    }

    impl Link {
        fn new(fps: u32) -> Self {
            let start = Instant::now();
            Self {
                flow: VideoFlow::new(fps, BITRATE, start),
                start,
                on_the_way: VecDeque::new(),
            }
        }

        /// Streams at 120 fps from `from` to `to` (ms). Returns how many frames were sent.
        fn stream(&mut self, (from, to): (u64, u64), delay: u64) -> usize {
            let mut sent = 0;
            for tick in 0.. {
                let now = from + tick * 25 / 3;
                if now >= to {
                    break;
                }
                while let Some(&(sequence, arrives)) = self.on_the_way.front()
                    && arrives <= now
                {
                    self.on_the_way.pop_front();
                    self.flow.acknowledge(sequence, at(self.start, arrives));
                }
                if self.flow.admits(at(self.start, now), 0, true) {
                    let sequence = self.flow.send(at(self.start, now));
                    let arrives = self
                        .on_the_way
                        .back()
                        .map_or(0, |&(_, last)| last)
                        .max(now + delay);
                    self.on_the_way.push_back((sequence, arrives));
                    sent += 1;
                }
            }
            sent
        }
    }

    #[test]
    fn a_quick_link_keeps_the_full_rate_and_bitrate() {
        let mut link = Link::new(120);
        assert_eq!(link.stream((0, 5_000), 4), 600);
        // Four milliseconds round trip at 120 fps: two frame intervals plus one frame more.
        assert_eq!(link.flow.window(), 4);
        assert_eq!(link.flow.take_bitrate_change(), None);
        assert_eq!(link.flow.bitrate(), BITRATE);
    }

    #[test]
    fn a_queue_lowers_the_bitrate_and_a_quiet_link_raises_it_again() {
        let mut link = Link::new(120);
        link.stream((0, 2_000), 5);
        // A brief slowdown lowers the bitrate once and is soon forgotten.
        link.stream((2_000, 2_600), 65);
        let lowered = link.flow.bitrate();
        assert!(lowered < BITRATE, "{lowered}");
        assert_eq!(link.flow.take_bitrate_change(), Some(lowered));
        assert_eq!(link.flow.take_bitrate_change(), None);
        link.stream((2_600, 5_000), 5);
        assert_eq!(link.flow.bitrate(), BITRATE);
        // A lasting one shows the link's limit: the bitrate goes down step by step and then
        // probes back up gently.
        link.stream((5_000, 8_000), 65);
        let limit = link.flow.bitrate();
        assert!(limit < lowered, "{limit}");
        assert!(limit >= link.flow.minimum_bitrate());
        link.stream((8_000, 11_000), 5);
        let probing = link.flow.bitrate();
        assert!(limit < probing && probing < BITRATE, "{probing}");
        link.stream((11_000, 25_000), 5);
        assert_eq!(link.flow.bitrate(), BITRATE);
    }

    #[test]
    fn holds_frames_beyond_the_window_and_counts_frames_in_the_encoder() {
        let start = Instant::now();
        let mut flow = VideoFlow::new(120, BITRATE, start);
        // Before any round trip is measured, 50 ms is assumed.
        assert_eq!(flow.window(), 9);
        for _ in 0..9 {
            assert!(flow.admits(start, 0, true));
            flow.send(start);
        }
        assert!(!flow.admits(start, 0, true));
        // A 3 ms round trip leaves room for four frames.
        flow.acknowledge(6, at(start, 3));
        assert_eq!(flow.window(), 4);
        assert!(flow.admits(at(start, 3), 0, true));
        assert!(!flow.admits(at(start, 3), 2, false));
        // Sequence numbers wrap: an acknowledgement covers the frames just before zero too.
        let mut flow = VideoFlow::new(120, BITRATE, start);
        flow.next_sequence = u32::MAX - 1;
        assert_eq!(flow.send(start), u32::MAX - 1);
        assert_eq!(flow.send(start), u32::MAX);
        assert_eq!(flow.send(start), 0);
        flow.acknowledge(0, at(start, 2));
        assert!(flow.unacknowledged.is_empty());
    }

    #[test]
    fn a_controller_that_never_acknowledges_is_not_held_back() {
        let start = Instant::now();
        let mut flow = VideoFlow::new(60, BITRATE, start);
        for ms in 0..20 {
            if flow.admits(at(start, ms * 100), 0, true) {
                flow.send(at(start, ms * 100));
            }
        }
        assert!(!flow.admits(at(start, 1_900), 0, true));
        assert!(flow.admits(at(start, 2_100), 0, true));
    }

    #[test]
    fn restarting_keeps_the_sequence_numbers() {
        let start = Instant::now();
        let mut flow = VideoFlow::new(120, BITRATE, start);
        flow.send(start);
        flow.send(start);
        flow.restart(60, 8_000_000);
        assert_eq!(flow.bitrate(), 8_000_000);
        assert_eq!(flow.send(start), 2);
        flow.acknowledge(2, at(start, 10));
        assert!(flow.unacknowledged.is_empty());
    }
}
