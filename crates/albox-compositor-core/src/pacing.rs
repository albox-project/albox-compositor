//! Debug-only frame-pacing aggregates for the compositor.
//!
//! Everything here is inert unless the cached `debug_on` flag is true. The flag
//! is refreshed from the debug sink at most once per second of the injected
//! clock, on every tick (idle ticks included), so the hot paths (commit, key,
//! queue, flip) read one bool and never touch the file system. Lines are
//! aggregates; only the first [`FLIP_LINE_CAP`] flips of a burst log a line of
//! their own.

use std::fmt::Write;
use std::time::{Duration, Instant};

use albox_ipc::debuglog::{debug_enabled, debug_line};

use crate::state::DEBUG_LOG_NAME;

/// How often the cached flag may be re-read from the sink.
pub const FLAG_REFRESH: Duration = Duration::from_secs(1);
/// A burst of flips ends after this long without a flip.
pub const QUIET_AFTER: Duration = Duration::from_millis(250);
/// Per-flip lines logged at the start of a burst.
pub const FLIP_LINE_CAP: u32 = 120;
/// Flips of one kind that stdout reports before it goes quiet.
pub const STDOUT_FLIP_CAP: u32 = 8;
/// Period of the tick-statistics line.
pub const TICK_STATS_PERIOD: Duration = Duration::from_secs(1);
/// Sample vectors never grow beyond this, whatever the burst length.
const SAMPLE_CAP: usize = 4096;

/// Decides which flips get their lines on stdout. That goes to the system log, so
/// an animation must not write there for every frame.
#[derive(Debug, Default)]
pub struct FlipLog {
    kind: Option<&'static str>,
    reported: u32,
}

impl FlipLog {
    /// True for every flip while debugging, otherwise for the first
    /// [`STDOUT_FLIP_CAP`] flips after the kind changed.
    pub fn wants(&mut self, kind: &'static str, debug: bool) -> bool {
        if self.kind != Some(kind) {
            self.kind = Some(kind);
            self.reported = 0;
        }
        if self.reported < STDOUT_FLIP_CAP {
            self.reported += 1;
            return true;
        }
        debug
    }
}

/// Where debug state is read and lines are written. Tests inject a counting sink.
pub trait PacingSink {
    /// True when the debug log currently exists.
    fn enabled(&mut self) -> bool;
    /// Write `<tag><fields> t_ms=<n>`; `build` appends the ` key=value` fields.
    fn line(&mut self, tag: &str, build: &mut dyn FnMut(&mut String));
}

/// The real sink: `/run/albox-debug/compositor.log`.
#[derive(Default)]
pub struct LogSink;

impl PacingSink for LogSink {
    fn enabled(&mut self) -> bool {
        debug_enabled(DEBUG_LOG_NAME)
    }

    fn line(&mut self, tag: &str, build: &mut dyn FnMut(&mut String)) {
        debug_line(DEBUG_LOG_NAME, tag, |out| build(out));
    }
}

/// min / median / max of `samples` as `(min, median, max)`; zeros when empty.
fn min_median_max(samples: &[f64]) -> (f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    let median = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    };
    (sorted[0], median, sorted[n - 1])
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn push_capped(samples: &mut Vec<f64>, value: f64) {
    if samples.len() < SAMPLE_CAP {
        samples.push(value);
    }
}

pub struct Pacing<S: PacingSink = LogSink> {
    sink: S,
    debug_on: bool,
    last_refresh: Option<Instant>,
    refresh_ms: f64,
    // Burst state, touched only while `debug_on`.
    burst_open: bool,
    last_flip: Option<Instant>,
    flips: u64,
    flip_lines: u32,
    kind: &'static str,
    intervals: Vec<f64>,
    key_lat: Vec<f64>,
    qlat: Vec<f64>,
    last_qlat: f64,
    /// Flips of the burst that showed a client buffer without a copy.
    direct: u64,
    dmabuf: u64,
    shm: u64,
    pending_key: Option<Instant>,
    pending_commit: Option<Instant>,
    // Pipeline stages of the burst.
    callbacks_at: Option<Instant>,
    queued_at: Option<Instant>,
    cb_commit: Vec<f64>,
    commit_render: Vec<f64>,
    sync: Vec<f64>,
    queue_flip: Vec<f64>,
    // Tick window counters.
    ticks: u64,
    renders: u64,
    empty: u64,
    window_flips: u64,
    stdout_lines: u64,
    window_start: Option<Instant>,
    last_events_len: usize,
    emitted_active: bool,
}

impl Default for Pacing<LogSink> {
    fn default() -> Self {
        Self::new(LogSink)
    }
}

impl<S: PacingSink> Pacing<S> {
    pub fn new(sink: S) -> Self {
        Self {
            sink,
            debug_on: false,
            last_refresh: None,
            refresh_ms: 1000.0 / 60.0,
            burst_open: false,
            last_flip: None,
            flips: 0,
            flip_lines: 0,
            kind: "client_content",
            intervals: Vec::new(),
            key_lat: Vec::new(),
            qlat: Vec::new(),
            last_qlat: 0.0,
            direct: 0,
            dmabuf: 0,
            shm: 0,
            pending_key: None,
            pending_commit: None,
            callbacks_at: None,
            queued_at: None,
            cb_commit: Vec::new(),
            commit_render: Vec::new(),
            sync: Vec::new(),
            queue_flip: Vec::new(),
            ticks: 0,
            renders: 0,
            empty: 0,
            window_flips: 0,
            stdout_lines: 0,
            window_start: None,
            last_events_len: 0,
            emitted_active: false,
        }
    }

    /// The cached flag. Hot paths read this and nothing else.
    pub fn debug_on(&self) -> bool {
        self.debug_on
    }

    pub fn sink(&self) -> &S {
        &self.sink
    }

    /// Output refresh in millihertz; sets the `refresh_ms` the `over2` count uses.
    pub fn set_refresh_millihz(&mut self, millihz: u32) {
        if millihz > 0 {
            self.refresh_ms = 1_000_000.0 / millihz as f64;
        }
    }

    fn reset_burst(&mut self) {
        self.burst_open = false;
        self.last_flip = None;
        self.flips = 0;
        self.flip_lines = 0;
        self.intervals.clear();
        self.key_lat.clear();
        self.qlat.clear();
        self.last_qlat = 0.0;
        self.direct = 0;
        self.dmabuf = 0;
        self.shm = 0;
        self.pending_key = None;
        self.pending_commit = None;
        self.callbacks_at = None;
        self.queued_at = None;
        self.cb_commit.clear();
        self.commit_render.clear();
        self.sync.clear();
        self.queue_flip.clear();
    }

    /// Make the debug paths run without a debug log (host tests only).
    #[doc(hidden)]
    pub fn force_debug_on(&mut self) {
        self.debug_on = true;
    }

    /// `(dmabuf, shm)` commits of the current burst (host tests only).
    #[doc(hidden)]
    pub fn buffer_counts(&self) -> (u64, u64) {
        (self.dmabuf, self.shm)
    }

    /// Refresh the cached flag when at least [`FLAG_REFRESH`] has passed.
    fn refresh_flag(&mut self, now: Instant) {
        let due = match self.last_refresh {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= FLAG_REFRESH,
        };
        if !due {
            return;
        }
        self.last_refresh = Some(now);
        let on = self.sink.enabled();
        if self.debug_on && !on {
            self.reset_burst();
            self.window_start = None;
            self.emitted_active = false;
            self.ticks = 0;
            self.renders = 0;
            self.empty = 0;
            self.window_flips = 0;
            self.stdout_lines = 0;
        }
        self.debug_on = on;
    }

    /// A key event was read from libinput.
    pub fn on_key(&mut self, now: Instant) {
        if !self.debug_on {
            return;
        }
        self.pending_key.get_or_insert(now);
    }

    /// `flush_clients` ran; closes the key-latency measurement.
    pub fn on_flush(&mut self, now: Instant) {
        if !self.debug_on {
            return;
        }
        if let Some(key) = self.pending_key.take() {
            push_capped(&mut self.key_lat, ms(now.saturating_duration_since(key)));
        }
    }

    /// A client committed a surface; `dmabuf` is the buffer type seen.
    pub fn on_commit(&mut self, now: Instant, dmabuf: bool) {
        if !self.debug_on {
            return;
        }
        self.pending_commit.get_or_insert(now);
        if let Some(sent) = self.callbacks_at.take() {
            push_capped(&mut self.cb_commit, ms(now.saturating_duration_since(sent)));
        }
        if dmabuf {
            self.dmabuf += 1;
        } else {
            self.shm += 1;
        }
    }

    /// Frame callbacks were flushed to the clients.
    pub fn on_callbacks_flushed(&mut self, now: Instant) {
        if !self.debug_on {
            return;
        }
        self.callbacks_at = Some(now);
    }

    /// A render is starting.
    pub fn on_render_start(&mut self, now: Instant) {
        if !self.debug_on {
            return;
        }
        if let Some(commit) = self.pending_commit {
            push_capped(
                &mut self.commit_render,
                ms(now.saturating_duration_since(commit)),
            );
        }
    }

    /// The wait for the GPU before queueing took `wait`.
    pub fn on_sync(&mut self, wait: Duration) {
        if !self.debug_on {
            return;
        }
        push_capped(&mut self.sync, ms(wait));
    }

    /// `render_frame` ran (a flip was not pending); `empty` is the frame's emptiness.
    pub fn on_render(&mut self, empty: bool) {
        if !self.debug_on {
            return;
        }
        self.renders += 1;
        if empty {
            self.empty += 1;
            // Nothing will be queued for this commit.
            self.pending_commit = None;
        }
    }

    /// A frame was queued to the display.
    pub fn on_queue(&mut self, now: Instant) {
        if !self.debug_on {
            return;
        }
        self.queued_at = Some(now);
        if let Some(commit) = self.pending_commit.take() {
            let latency = ms(now.saturating_duration_since(commit));
            self.last_qlat = latency;
            push_capped(&mut self.qlat, latency);
        }
    }

    /// Stdout lines the render path printed (idle-cost evidence).
    pub fn add_stdout_lines(&mut self, count: u64) {
        if !self.debug_on {
            return;
        }
        self.stdout_lines += count;
    }

    /// A flip completed. `kind` is the DRM kind name (`CLIENT_CONTENT`, ...);
    /// `direct` means the display showed a client buffer without a copy.
    pub fn on_flip(&mut self, now: Instant, id: u64, kind: &str, direct: bool) {
        if !self.debug_on {
            return;
        }
        if !self.burst_open {
            self.burst_open = true;
            self.last_flip = None;
            self.flips = 0;
            self.flip_lines = 0;
            self.intervals.clear();
        }
        self.kind = match kind {
            "CLIENT_CONTENT" => "client_content",
            "ERROR_SCREEN" => "error_screen",
            _ => "clear_only",
        };
        let dt = self
            .last_flip
            .map(|last| ms(now.saturating_duration_since(last)));
        if let Some(dt) = dt {
            push_capped(&mut self.intervals, dt);
        }
        self.last_flip = Some(now);
        if let Some(queued) = self.queued_at.take() {
            push_capped(
                &mut self.queue_flip,
                ms(now.saturating_duration_since(queued)),
            );
        }
        self.flips += 1;
        self.direct += u64::from(direct);
        self.window_flips += 1;
        if self.flip_lines < FLIP_LINE_CAP {
            self.flip_lines += 1;
            let qlat = self.last_qlat;
            self.sink.line("COMPOSITOR_PRESENT", &mut |out| {
                let _ = write!(
                    out,
                    " id={id} dt_ms={:.1} qlat_ms={qlat:.1}",
                    dt.unwrap_or(0.0)
                );
            });
        }
    }

    fn emit_present_stats(&mut self) {
        let (min, median, max) = min_median_max(&self.intervals);
        let over2 = self
            .intervals
            .iter()
            .filter(|dt| **dt > 2.0 * self.refresh_ms)
            .count();
        let (kmin, kmed, kmax) = min_median_max(&self.key_lat);
        let (qmin, qmed, qmax) = min_median_max(&self.qlat);
        let frames = self.flips;
        let refresh = self.refresh_ms;
        let kind = self.kind;
        let (direct, dmabuf, shm) = (self.direct, self.dmabuf, self.shm);
        self.sink.line("COMPOSITOR_PRESENT_STATS", &mut |out| {
            let _ = write!(
                out,
                " frames={frames} min_ms={min:.1} median_ms={median:.1} max_ms={max:.1} \
                 over2={over2} refresh_ms={refresh:.1} kind={kind} dmabuf={dmabuf} shm={shm} \
                 key_lat_min_ms={kmin:.1} key_lat_median_ms={kmed:.1} key_lat_max_ms={kmax:.1} \
                 qlat_min_ms={qmin:.1} qlat_median_ms={qmed:.1} qlat_max_ms={qmax:.1} direct={direct}"
            );
        });
    }

    fn emit_pipeline_stats(&mut self) {
        let (_, cmed, cmax) = min_median_max(&self.cb_commit);
        let (_, rmed, rmax) = min_median_max(&self.commit_render);
        let (_, smed, smax) = min_median_max(&self.sync);
        let (_, fmed, fmax) = min_median_max(&self.queue_flip);
        let (commits, flips) = (self.dmabuf + self.shm, self.flips);
        self.sink.line("COMPOSITOR_PIPELINE_STATS", &mut |out| {
            let _ = write!(
                out,
                " commits={commits} flips={flips} \
                 cb_commit_median_ms={cmed:.1} cb_commit_max_ms={cmax:.1} \
                 commit_render_median_ms={rmed:.1} commit_render_max_ms={rmax:.1} \
                 sync_median_ms={smed:.1} sync_max_ms={smax:.1} \
                 queue_flip_median_ms={fmed:.1} queue_flip_max_ms={fmax:.1}"
            );
        });
    }

    /// One loop tick. `events_len` is a count only (never a clone); pass 0 when
    /// [`Self::debug_on`] is false. Idle ticks come here too.
    pub fn tick(&mut self, now: Instant, events_len: usize) {
        self.refresh_flag(now);
        if !self.debug_on {
            return;
        }
        self.ticks += 1;
        if self.burst_open {
            if let Some(last) = self.last_flip {
                if now.saturating_duration_since(last) >= QUIET_AFTER {
                    self.emit_present_stats();
                    self.emit_pipeline_stats();
                    self.reset_burst();
                }
            }
        }
        let start = *self.window_start.get_or_insert(now);
        if now.saturating_duration_since(start) < TICK_STATS_PERIOD {
            return;
        }
        let active = self.renders > 0
            || self.window_flips > 0
            || self.stdout_lines > 0
            || events_len != self.last_events_len;
        if active || self.emitted_active {
            let (_, kmed, _) = min_median_max(&self.key_lat);
            let (_, qmed, _) = min_median_max(&self.qlat);
            let (ticks, renders, empty, flips, stdout) = (
                self.ticks,
                self.renders,
                self.empty,
                self.window_flips,
                self.stdout_lines,
            );
            self.sink.line("COMPOSITOR_TICK_STATS", &mut |out| {
                let _ = write!(
                    out,
                    " ticks={ticks} renders={renders} empty={empty} flips={flips} \
                     events_len={events_len} stdout_lines={stdout} \
                     key_lat_median_ms={kmed:.1} qlat_median_ms={qmed:.1}"
                );
            });
        }
        self.emitted_active = active;
        self.last_events_len = events_len;
        self.window_start = Some(now);
        self.ticks = 0;
        self.renders = 0;
        self.empty = 0;
        self.window_flips = 0;
        self.stdout_lines = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::flip_tests::line_grammar_ok;

    #[derive(Default)]
    struct Counting {
        on: bool,
        enabled_calls: u32,
        lines: Vec<String>,
    }

    impl PacingSink for Counting {
        fn enabled(&mut self) -> bool {
            self.enabled_calls += 1;
            self.on
        }
        fn line(&mut self, tag: &str, build: &mut dyn FnMut(&mut String)) {
            let mut out = tag.to_string();
            build(&mut out);
            // debug_line appends t_ms last.
            out.push_str(" t_ms=1");
            self.lines.push(out);
        }
    }

    fn at(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    fn enabled_pacing(base: Instant) -> Pacing<Counting> {
        let mut pacing = Pacing::new(Counting {
            on: true,
            ..Counting::default()
        });
        pacing.tick(base, 0);
        assert!(pacing.debug_on());
        pacing
    }

    #[test]
    fn stdout_reports_only_the_first_flips_of_a_kind() {
        let mut log = FlipLog::default();
        let mut count = |kind, debug| (0..1000).filter(|_| log.wants(kind, debug)).count();
        assert_eq!(count("CLEAR_ONLY", false), 8);
        assert_eq!(count("CLIENT_CONTENT", false), 8);
        assert_eq!(count("CLIENT_CONTENT", false), 0, "same animation");
        assert_eq!(count("CLIENT_CONTENT", true), 1000, "debug log on");
        assert_eq!(count("CLIENT_CONTENT", false), 0, "debug log off again");
        assert_eq!(count("ERROR_SCREEN", false), 8, "a new kind is reported");
    }

    #[test]
    fn present_stats_text_is_exact() {
        let base = Instant::now();
        let mut pacing = enabled_pacing(base);
        pacing.set_refresh_millihz(60_000);
        // Key at 0 ms, flushed at 4 ms; commit at 10 ms queued at 14 ms.
        pacing.on_key(at(base, 0));
        pacing.on_flush(at(base, 4));
        pacing.on_commit(at(base, 10), true);
        pacing.on_commit(at(base, 11), false);
        pacing.on_queue(at(base, 14));
        // Flips at 20, 36, 56, 156 -> intervals 16, 20, 100.
        for (i, t) in [20u64, 36, 56, 156].into_iter().enumerate() {
            pacing.on_flip(at(base, t), i as u64 + 1, "CLIENT_CONTENT", i > 0);
        }
        pacing.tick(at(base, 500), 0);
        let stats = pacing
            .sink()
            .lines
            .iter()
            .find(|l| l.starts_with("COMPOSITOR_PRESENT_STATS"))
            .expect("stats line");
        assert_eq!(
            stats,
            "COMPOSITOR_PRESENT_STATS frames=4 min_ms=16.0 median_ms=20.0 max_ms=100.0 \
             over2=1 refresh_ms=16.7 kind=client_content dmabuf=1 shm=1 \
             key_lat_min_ms=4.0 key_lat_median_ms=4.0 key_lat_max_ms=4.0 \
             qlat_min_ms=4.0 qlat_median_ms=4.0 qlat_max_ms=4.0 direct=3 t_ms=1"
        );
        assert!(line_grammar_ok(stats));
        let flips: Vec<_> = pacing
            .sink()
            .lines
            .iter()
            .filter(|l| l.starts_with("COMPOSITOR_PRESENT "))
            .collect();
        assert_eq!(flips.len(), 4);
        assert_eq!(
            flips[1],
            "COMPOSITOR_PRESENT id=2 dt_ms=16.0 qlat_ms=4.0 t_ms=1"
        );
        assert!(flips.iter().all(|l| line_grammar_ok(l)));
    }

    #[test]
    fn pipeline_stats_text_is_exact() {
        let base = Instant::now();
        let mut pacing = enabled_pacing(base);
        pacing.on_callbacks_flushed(at(base, 0));
        pacing.on_commit(at(base, 6), true);
        pacing.on_render_start(at(base, 9));
        pacing.on_render(false);
        pacing.on_sync(Duration::from_millis(2));
        pacing.on_queue(at(base, 11));
        pacing.on_flip(at(base, 24), 1, "CLIENT_CONTENT", false);
        pacing.tick(at(base, 500), 0);
        let lines = &pacing.sink().lines;
        let stats = lines
            .iter()
            .position(|l| l.starts_with("COMPOSITOR_PRESENT_STATS"))
            .expect("present stats");
        assert_eq!(
            lines[stats + 1],
            "COMPOSITOR_PIPELINE_STATS commits=1 flips=1 cb_commit_median_ms=6.0 \
             cb_commit_max_ms=6.0 commit_render_median_ms=3.0 commit_render_max_ms=3.0 \
             sync_median_ms=2.0 sync_max_ms=2.0 queue_flip_median_ms=13.0 \
             queue_flip_max_ms=13.0 t_ms=1"
        );
        assert!(line_grammar_ok(&lines[stats + 1]));
    }

    #[test]
    fn empty_render_does_not_start_the_next_latency() {
        let base = Instant::now();
        let mut pacing = enabled_pacing(base);
        pacing.on_commit(at(base, 0), false);
        pacing.on_render(true);
        pacing.on_commit(at(base, 5_000), false);
        pacing.on_queue(at(base, 5_003));
        assert_eq!(pacing.qlat, [3.0]);
    }

    #[test]
    fn median_of_even_samples_and_latency_extremes() {
        let base = Instant::now();
        let mut pacing = enabled_pacing(base);
        for (key, flush) in [(0u64, 2u64), (10, 18), (30, 36), (40, 42)] {
            pacing.on_key(at(base, key));
            pacing.on_flush(at(base, flush));
        }
        pacing.on_flip(at(base, 100), 1, "CLIENT_CONTENT", false);
        pacing.tick(at(base, 400), 0);
        let stats = &pacing
            .sink()
            .lines
            .iter()
            .find(|l| l.starts_with("COMPOSITOR_PRESENT_STATS"))
            .unwrap();
        // key latencies 2, 8, 6, 2 -> min 2.0, median (2+6)/2 = 4.0, max 8.0
        assert!(
            stats.contains("key_lat_min_ms=2.0 key_lat_median_ms=4.0 key_lat_max_ms=8.0"),
            "{stats}"
        );
        assert!(stats.contains("frames=1 min_ms=0.0"), "{stats}");
    }

    #[test]
    fn flag_false_costs_nothing_over_10000_flips() {
        let base = Instant::now();
        let mut pacing = Pacing::new(Counting::default());
        pacing.tick(base, 0);
        assert!(!pacing.debug_on());
        let calls = pacing.sink().enabled_calls;
        for i in 0..10_000u64 {
            let t = at(base, i % 900);
            pacing.on_key(t);
            pacing.on_flush(t);
            pacing.on_commit(t, i % 2 == 0);
            pacing.on_callbacks_flushed(t);
            pacing.on_render_start(t);
            pacing.on_render(false);
            pacing.on_sync(Duration::from_millis(1));
            pacing.on_queue(t);
            pacing.add_stdout_lines(3);
            pacing.on_flip(t, i, "CLIENT_CONTENT", false);
        }
        assert!(pacing.sink().lines.is_empty(), "no line built");
        assert_eq!(
            pacing.sink().enabled_calls,
            calls,
            "no flag read on hot paths"
        );
        assert!(pacing.pending_key.is_none() && pacing.pending_commit.is_none());
        assert!(pacing.last_flip.is_none(), "no Instant stored");
        assert!(pacing.intervals.is_empty() && pacing.key_lat.is_empty() && pacing.qlat.is_empty());
        assert!(pacing.callbacks_at.is_none() && pacing.queued_at.is_none());
        assert!(pacing.cb_commit.is_empty() && pacing.commit_render.is_empty());
        assert!(pacing.sync.is_empty() && pacing.queue_flip.is_empty());
        assert_eq!(
            (pacing.flips, pacing.dmabuf, pacing.shm, pacing.renders),
            (0, 0, 0, 0)
        );
    }

    #[test]
    fn real_sink_absent_logs_nothing() {
        // The real file does not exist in the test environment unless a board enabled it.
        let mut sink = LogSink;
        if !sink.enabled() {
            let mut built = false;
            sink.line("COMPOSITOR_PRESENT", &mut |_| built = true);
            assert!(!built);
        }
    }

    #[test]
    fn flag_refresh_at_most_once_per_second_and_on_idle_ticks() {
        let base = Instant::now();
        let mut pacing = Pacing::new(Counting::default());
        // 5 s of 16 ms idle ticks with no flips at all.
        for i in 0..313u64 {
            pacing.tick(at(base, i * 16), 0);
        }
        let calls = pacing.sink().enabled_calls;
        assert!((5..=6).contains(&calls), "refreshes: {calls}");
        // Enabling is not seen inside the second, but is seen on an idle tick after it.
        pacing.sink.on = true;
        let last = 312 * 16;
        pacing.tick(at(base, last + 16), 0);
        assert!(!pacing.debug_on());
        pacing.tick(at(base, last + 1_100), 0);
        assert!(pacing.debug_on(), "idle tick picks up the file after 1 s");
    }

    #[test]
    fn tick_stats_silent_when_idle_and_one_trailing_line() {
        let base = Instant::now();
        let mut pacing = enabled_pacing(base);
        // Idle for 5 s: nothing.
        for i in 1..=313u64 {
            pacing.tick(at(base, i * 16), 7);
        }
        let first = pacing.sink().lines.len();
        // The first window sees events_len change 0 -> 7 once; that is the only activity.
        assert!(first <= 2, "{:?}", pacing.sink().lines);
        let before = pacing.sink().lines.len();
        for i in 314..=700u64 {
            pacing.tick(at(base, i * 16), 7);
        }
        assert_eq!(
            pacing.sink().lines.len(),
            before,
            "unchanged idle window is silent"
        );
        // Activity window.
        pacing.on_render(false);
        pacing.on_render(true);
        pacing.on_flip(at(base, 12_000), 1, "CLEAR_ONLY", false);
        pacing.tick(at(base, 12_100), 7);
        pacing.tick(at(base, 13_200), 7);
        let ticks: Vec<_> = pacing
            .sink()
            .lines
            .iter()
            .filter(|l| l.starts_with("COMPOSITOR_TICK_STATS"))
            .cloned()
            .collect();
        let active = ticks.iter().find(|l| l.contains("renders=2")).unwrap();
        assert!(
            active.contains("renders=2 empty=1 flips=1 events_len=7"),
            "{active}"
        );
        assert!(line_grammar_ok(active));
        // The window after the active one is the single trailing line (all zero), then silence.
        let trailing = ticks.last().unwrap();
        assert!(trailing.contains("renders=0 empty=0 flips=0"), "{trailing}");
        let count = ticks.len();
        pacing.tick(at(base, 14_400), 7);
        pacing.tick(at(base, 15_600), 7);
        pacing.tick(at(base, 16_800), 7);
        let after = pacing
            .sink()
            .lines
            .iter()
            .filter(|l| l.starts_with("COMPOSITOR_TICK_STATS"))
            .count();
        assert_eq!(after, count, "silent after the trailing line");
    }

    #[test]
    fn idle_path_adds_no_render_and_counts_events_by_value() {
        let base = Instant::now();
        let mut pacing = enabled_pacing(base);
        for i in 1..=1000u64 {
            pacing.tick(at(base, i * 16), 3);
        }
        // Instrumentation never renders: render and flip counters only move via
        // on_render/on_flip, which the idle tick path does not call. `tick` takes
        // the events length by value, so it cannot clone the event vector.
        assert_eq!(
            (pacing.renders, pacing.window_flips, pacing.flips),
            (0, 0, 0)
        );
    }

    #[test]
    fn flip_lines_capped_per_burst() {
        let base = Instant::now();
        let mut pacing = enabled_pacing(base);
        for i in 0..200u64 {
            pacing.on_flip(at(base, i * 16), i, "CLIENT_CONTENT", false);
        }
        let n = pacing
            .sink()
            .lines
            .iter()
            .filter(|l| l.starts_with("COMPOSITOR_PRESENT "))
            .count();
        assert_eq!(n, FLIP_LINE_CAP as usize);
    }
}
