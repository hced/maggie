//! Opt-in synthetic pan benchmark (`MAGGIE_BENCH=<milliseconds>`).
//!
//! Panning performance is otherwise judged by feel. This module makes it
//! measurable: when `MAGGIE_BENCH` is set, Maggie waits for the launch capture
//! and centering, then drives its **real pointer-motion path** (the same
//! `PointerHandler::pointer_frame` dispatch a physical mouse goes through) with
//! a synthetic, smoothly moving pointer for the requested duration, and
//! reports:
//!
//! - **submit cost** — how long one `draw_frame` (sprite build + upload +
//!   EGL swap) takes, p50/p95/p99/max;
//! - **frame gap** — the interval between frame starts, which shows whether the
//!   redraw scheduling is actually locked to the compositor;
//! - **input → submit** — from the scheduled time of the oldest pointer event
//!   that the frame renders to the end of that frame (the in-app latency);
//! - **1:1 tracking** — total hand travel (in capture px) versus total view
//!   travel, and the rendered view center versus the center the hand asked for
//!   (in capture px). A ratio of 1.0000 with a sub-pixel error is "1:1".
//!
//! Example:
//!
//! ```text
//! MAGGIE_BENCH=3000 maggie
//! MAGGIE_BENCH=3000 MAGGIE_BENCH_HZ=1000 maggie
//! ```
//!
//! The benchmark is deliberately honest about its scope: it measures the
//! client side (event → frame submitted to the compositor). Display latency
//! additionally contains the compositor's own one-frame scheduling, which a
//! client cannot measure without presentation timestamps.

use std::time::{Duration, Instant};

/// The compositor reports presentation timestamps on its chosen clock; KWin
/// and wlroots both use `CLOCK_MONOTONIC`, which is the clock Rust's `Instant`
/// is built on — so a timestamp can be compared with an event time.
pub fn monotonic_ns() -> u64 {
    let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// Benchmark settings parsed from the environment.
#[derive(Debug, Clone)]
pub struct BenchConfig {
    pub duration: Duration,
    pub hz: f64,
}

impl BenchConfig {
    /// `MAGGIE_BENCH` = duration in ms (`1`/`true`/`on` = 2000 ms, `0`/`off` =
    /// disabled). `MAGGIE_BENCH_HZ` = synthetic pointer event rate (default
    /// 1000 Hz, the polling rate of a high-rate mouse).
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("MAGGIE_BENCH").ok()?;
        let raw = raw.trim().to_ascii_lowercase();
        if matches!(raw.as_str(), "" | "0" | "off" | "false" | "no") {
            return None;
        }
        let ms = match raw.as_str() {
            "1" | "true" | "on" | "yes" => 2000,
            other => other.parse::<u64>().unwrap_or(2000),
        };
        let hz = std::env::var("MAGGIE_BENCH_HZ")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .unwrap_or(1000.0)
            .clamp(60.0, 8000.0);
        Some(Self {
            duration: Duration::from_millis(ms.clamp(200, 60_000)),
            hz,
        })
    }
}

/// One running benchmark: the synthetic path plus the collected samples.
pub struct PanBench {
    duration: Duration,
    period: Duration,
    start: Instant,
    next_event: Instant,
    /// Surface position the synthetic pointer starts from (the real pointer's
    /// position, so the first event is a zero delta and nothing jumps).
    pos0: (f64, f64),
    amp: (f64, f64),
    omega: f64,
    /// View center and capture/logical scale at the start: the expected view
    /// center for any pointer position is `view0 + (pos - pos0) * scale`.
    view0: (f64, f64),
    scale: (f64, f64),
    zoom: f64,
    surface: (f64, f64),
    capture: (f64, f64),
    // --- configuration-free running state ---
    position: (f64, f64),
    last_event: Instant,
    last_draw_at: Option<Instant>,
    // --- samples ---
    events: u64,
    draws: u64,
    callbacks: u64,
    pending_waits: u64,
    presented: u64,
    discarded: u64,
    frame_hz: f64,
    instant0: Instant,
    mono0: u64,
    submit_ns: Vec<u64>,
    photon_ns: Vec<u64>,
    callback_gap_ns: Vec<u64>,
    last_callback: Option<Instant>,
    /// Monotonic time of the oldest pointer event that the last draw consumed.
    last_draw_event_mono: Option<u64>,
    /// Monotonic time of the newest pointer sample that the last draw shows —
    /// what determines whether the picture keeps up with the hand.
    last_draw_newest_mono: Option<u64>,
    gap_ns: Vec<u64>,
    latency_ns: Vec<u64>,
    hand_px: f64,
    view_px: f64,
    error_sum: f64,
    error_max: f64,
    error_n: u64,
    last_view: Option<(f64, f64)>,
    pending_since: Option<Instant>,
    last_draw_start: Option<Instant>,
}

impl PanBench {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        now: Instant,
        cfg: &BenchConfig,
        surface: (f64, f64),
        capture: (f64, f64),
        zoom: f64,
        pointer: (f64, f64),
        view_center: (f64, f64),
        scale: (f64, f64),
        frame_hz: f64,
    ) -> Self {
        // Keep the sweep inside the surface (85 % of the room to each edge, so
        // the view never gets clamped at a capture wall and the fidelity
        // comparison stays meaningful).
        let room_x = pointer.0.min(surface.0 - pointer.0).max(0.0);
        let room_y = pointer.1.min(surface.1 - pointer.1).max(0.0);
        let amp = ((room_x * 0.85).max(8.0), (room_y * 0.85).max(8.0));
        // Peak horizontal speed ~1200 logical px/s — a normal deliberate hand.
        let omega = (1200.0 / amp.0).clamp(1.0, 8.0);
        let period = Duration::from_secs_f64(1.0 / cfg.hz);
        Self {
            duration: cfg.duration,
            period,
            start: now,
            next_event: now,
            pos0: pointer,
            amp,
            omega,
            view0: view_center,
            scale,
            zoom,
            surface,
            capture,
            position: pointer,
            last_event: now,
            last_draw_at: None,
            events: 0,
            draws: 0,
            callbacks: 0,
            pending_waits: 0,
            presented: 0,
            discarded: 0,
            frame_hz,
            instant0: now,
            mono0: monotonic_ns(),
            submit_ns: Vec::new(),
            photon_ns: Vec::new(),
            callback_gap_ns: Vec::new(),
            last_callback: None,
            last_draw_event_mono: None,
            last_draw_newest_mono: None,
            gap_ns: Vec::new(),
            latency_ns: Vec::new(),
            hand_px: 0.0,
            view_px: 0.0,
            error_sum: 0.0,
            error_max: 0.0,
            error_n: 0,
            last_view: None,
            pending_since: None,
            last_draw_start: None,
        }
    }

    /// The synthetic pointer position at `seconds` after the start: a slow
    /// Lissajous sweep, so both axes pan with continuously varying speed.
    fn position_at(&self, seconds: f64) -> (f64, f64) {
        (
            self.pos0.0 + self.amp.0 * (self.omega * seconds).sin(),
            self.pos0.1 + self.amp.1 * (self.omega * 0.5 * seconds).sin(),
        )
    }

    /// All synthetic motion events due by `now`, in order. Inject each one
    /// through the real pointer path.
    pub fn pump(&mut self, now: Instant) -> Vec<(f64, f64)> {
        let mut out = Vec::new();
        while self.next_event <= now {
            let rel = self.next_event.duration_since(self.start);
            let pos = self.position_at(rel.as_secs_f64());
            if self.pending_since.is_none() {
                self.pending_since = Some(self.next_event);
            }
            if self.events > 0 {
                let dx = (pos.0 - self.position.0) * self.scale.0;
                let dy = (pos.1 - self.position.1) * self.scale.1;
                self.hand_px += dx.hypot(dy);
            }
            self.position = pos;
            self.last_event = self.next_event;
            self.events += 1;
            out.push(pos);
            self.next_event += self.period;
            // Never spend the whole loop catching up on a backlog.
            if out.len() >= 4096 {
                break;
            }
        }
        out
    }

    /// When the next synthetic event is due (drives the event-loop poll bound).
    pub fn time_until_next(&self) -> Duration {
        self.next_event
            .saturating_duration_since(Instant::now())
    }

    /// Record one compositor frame callback (the pacing signal).
    pub fn on_frame_callback(&mut self, now: Instant) {
        self.callbacks += 1;
        if let Some(prev) = self.last_callback {
            self.callback_gap_ns
                .push((now - prev).as_nanos() as u64);
        }
        self.last_callback = Some(now);
    }

    /// Record a motion event that was coalesced behind an in-flight frame.
    pub fn on_pending_wait(&mut self) {
        self.pending_waits += 1;
    }

    /// The compositor reported that a frame was displayed: the timestamp is the
    /// vblank the frame landed on (on its own clock, see [`monotonic_ns`]), so
    /// `presented - oldest event in that frame` is the true input → photon
    /// latency. A timestamp that does not line up with our clock is ignored
    /// rather than reported as a measurement.
    pub fn on_presented(&mut self, presented_ns: u64, newest_event_mono: Option<u64>) {
        let Some(event_mono) = newest_event_mono else {
            return;
        };
        let now_mono = monotonic_ns();
        if presented_ns > now_mono + 50_000_000 || presented_ns + 1_000_000_000 < now_mono {
            return;
        }
        self.presented += 1;
        self.photon_ns.push(presented_ns.saturating_sub(event_mono));
    }

    /// The compositor discarded a committed frame (it was superseded before
    /// being displayed). Counted so the presented rate is not over-reported.
    pub fn on_discarded(&mut self) {
        self.discarded += 1;
    }

    /// Monotonic time of the newest pointer sample injected so far (attached
    /// to each committed frame so its presentation can be attributed).
    pub fn newest_event_mono(&self) -> u64 {
        self.mono_of(self.last_event)
    }

    /// Convert an `Instant` into the compositor's monotonic clock (same rate,
    /// anchored at the benchmark start).
    fn mono_of(&self, t: Instant) -> u64 {
        self.mono0 + t.saturating_duration_since(self.instant0).as_nanos() as u64
    }

    /// Record one completed frame: when it started, how long it took, and the
    /// view center it rendered.
    pub fn on_draw(&mut self, started: Instant, elapsed: Duration, view: Option<(f64, f64)>) {
        let end = started + elapsed;
        self.draws += 1;
        self.submit_ns.push(elapsed.as_nanos() as u64);
        if let Some(prev) = self.last_draw_start {
            self.gap_ns.push((started - prev).as_nanos() as u64);
        }
        self.last_draw_start = Some(started);
        self.last_draw_at = Some(end);
        if let Some(since) = self.pending_since.take() {
            self.latency_ns.push((end - since).as_nanos() as u64);
            self.last_draw_event_mono = Some(self.mono_of(since));
        }
        self.last_draw_newest_mono = Some(self.mono_of(self.last_event));
        if let Some(view) = view {
            let expected = (
                self.view0.0 + (self.position.0 - self.pos0.0) * self.scale.0,
                self.view0.1 + (self.position.1 - self.pos0.1) * self.scale.1,
            );
            let error = (view.0 - expected.0).hypot(view.1 - expected.1);
            self.error_sum += error;
            self.error_max = self.error_max.max(error);
            self.error_n += 1;
            if let Some(prev) = self.last_view {
                self.view_px += (view.0 - prev.0).hypot(view.1 - prev.1);
            }
            self.last_view = Some(view);
        }
    }

    /// Done once the measurement window has elapsed *and* the last injected
    /// state has been rendered (so the final frame is part of the numbers).
    pub fn finished(&self, now: Instant) -> bool {
        let elapsed = now.duration_since(self.start);
        if elapsed >= self.duration + Duration::from_secs(2) {
            return true;
        }
        elapsed >= self.duration
            && self.draws > 0
            && self
                .last_draw_at
                .is_some_and(|drawn| drawn >= self.last_event)
    }

    pub fn report(&self) -> String {
        let secs = self
            .last_draw_at
            .unwrap_or(self.start)
            .duration_since(self.start)
            .as_secs_f64()
            .max(1e-9);
        let draw_rate = self.draws as f64 / secs;
        let ratio = if self.hand_px > 1.0 {
            self.view_px / self.hand_px
        } else {
            1.0
        };
        let mean_error = if self.error_n > 0 {
            self.error_sum / self.error_n as f64
        } else {
            0.0
        };
        let submit_p50 = pct_ms(&self.submit_ns, 0.50);
        let submit_p99 = pct_ms(&self.submit_ns, 0.99);
        let gap_p50 = pct_ms(&self.gap_ns, 0.50);
        let gap_p95 = pct_ms(&self.gap_ns, 0.95);
        let lat_p50 = pct_ms(&self.latency_ns, 0.50);
        let lat_p95 = pct_ms(&self.latency_ns, 0.95);
        let ratio_ok = (ratio - 1.0).abs() <= 0.01;
        // Pacing: at most ~one commit per panel refresh. 30 % headroom absorbs
        // the measurement window's edges; a client that commits per input
        // event lands an order of magnitude above this.
        let paced = draw_rate <= self.frame_hz * 1.3;
        let pass = ratio_ok && self.error_max <= 1.5 && submit_p99 <= 5.0 && paced;
        format!(
            "pan bench (synthetic motion through the real pointer path)\n\
             \x20 window    {secs:.2} s @ {hz:.0} Hz | surface {sw:.0}x{sh:.0} | capture {cw:.0}x{ch:.0} | zoom {zoom:.2}x\n\
             \x20 events    {events} | draws {draws} ({draw_rate:.1} /s) | callbacks {callbacks} | coalesced {pending_waits}\n\
             \x20 submit    p50 {submit_p50:.2} ms | p95 {submit_p95:.2} ms | p99 {submit_p99:.2} ms | max {submit_max:.2} ms\n\
             \x20 frame gap p50 {gap_p50:.2} ms | p95 {gap_p95:.2} ms | max {gap_max:.2} ms\n\
             \x20 input->submit p50 {lat_p50:.2} ms | p95 {lat_p95:.2} ms | max {lat_max:.2} ms\n\
             \x20 input->photon p50 {ph_p50:.2} ms | p95 {ph_p95:.2} ms | max {ph_max:.2} ms | presented {presented}, discarded {discarded}\n\
             \x20 1:1       hand {hand:.1} px | view {view:.1} px | ratio {ratio:.4} | error mean {mean_error:.2} px, max {err_max:.2} px\n\
             \x20 verdict   {verdict}",
            secs = secs,
            hz = 1.0 / self.period.as_secs_f64(),
            sw = self.surface.0,
            sh = self.surface.1,
            cw = self.capture.0,
            ch = self.capture.1,
            zoom = self.zoom,
            events = self.events,
            draws = self.draws,
            draw_rate = draw_rate,
            callbacks = self.callbacks,
            pending_waits = self.pending_waits,
            submit_p50 = submit_p50,
            submit_p95 = pct_ms(&self.submit_ns, 0.95),
            submit_p99 = submit_p99,
            submit_max = self.submit_ns.iter().copied().max().unwrap_or(0) as f64 / 1e6,
            gap_p50 = gap_p50,
            gap_p95 = gap_p95,
            gap_max = self.gap_ns.iter().copied().max().unwrap_or(0) as f64 / 1e6,
            lat_p50 = lat_p50,
            lat_p95 = lat_p95,
            lat_max = self.latency_ns.iter().copied().max().unwrap_or(0) as f64 / 1e6,
            ph_p50 = pct_ms(&self.photon_ns, 0.50),
            ph_p95 = pct_ms(&self.photon_ns, 0.95),
            ph_max = self.photon_ns.iter().copied().max().unwrap_or(0) as f64 / 1e6,
            presented = self.presented,
            discarded = self.discarded,
            hand = self.hand_px,
            view = self.view_px,
            ratio = ratio,
            mean_error = mean_error,
            err_max = self.error_max,
            verdict = if pass { "PASS" } else { "FAIL" },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bench() -> PanBench {
        let cfg = BenchConfig {
            duration: Duration::from_millis(500),
            hz: 1000.0,
        };
        PanBench::new(
            Instant::now(),
            &cfg,
            (2000.0, 1250.0),
            (3200.0, 2000.0),
            2.0,
            (1000.0, 625.0),
            (1600.0, 1000.0),
            (1.6, 1.6),
            120.0,
        )
    }

    #[test]
    fn pump_emits_one_event_per_millisecond_inside_the_surface() {
        let mut bench = bench();
        let batch = bench.pump(bench.start + Duration::from_millis(100));
        assert_eq!(batch.len(), 101);
        for (x, y) in &batch {
            assert!((0.0..=2000.0).contains(x), "x {x} outside surface");
            assert!((0.0..=1250.0).contains(y), "y {y} outside surface");
        }
        assert!(bench.hand_px > 0.0);
        assert_eq!(bench.events, 101);
    }

    #[test]
    fn presented_latency_only_uses_timestamps_on_our_clock() {
        let mut bench = bench();
        bench.pump(bench.start);
        bench.on_draw(bench.start, Duration::from_micros(300), Some((1600.0, 1000.0)));
        let newest = bench.last_draw_newest_mono;
        // A timestamp from another clock (e.g. zero) is ignored, not reported.
        bench.on_presented(0, newest);
        assert_eq!(bench.presented, 0);
        assert!(bench.photon_ns.is_empty());
        // A real vblank 8 ms from now is recorded.
        bench.on_presented(monotonic_ns() + 8_000_000, newest);
        assert_eq!(bench.presented, 1);
        assert_eq!(bench.photon_ns.len(), 1);
    }

    #[test]
    fn report_states_a_verdict() {
        let mut bench = bench();
        bench.pump(bench.start);
        bench.on_draw(bench.start, Duration::from_micros(300), Some((1600.0, 1000.0)));
        let newest = bench.last_draw_newest_mono;
        bench.on_presented(monotonic_ns(), newest);
        let report = bench.report();
        assert!(report.contains("verdict"));
        assert!(report.contains("1:1"));
    }
}

fn pct_ms(samples: &[u64], p: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)] as f64 / 1e6
}
