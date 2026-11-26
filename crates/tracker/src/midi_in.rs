//! External MIDI clock as master: 24 ticks per beat arrive on the MIDI
//! input and this turns them into the same `Grid` the tracker and the manual
//! clock produce, so the click, the MIDI clock output and the sequencers do
//! not care who is in charge.
//!
//! The tick times are noisy (USB delivers them a millisecond or two late,
//! in bursts), so the grid is a least-squares fit over the last `FIT_TICKS`
//! ticks rather than the last tick itself: the tempo is the slope, the phase
//! the intercept. That follows a DAW tempo ramp within a beat and keeps a
//! steady clock's jitter out of the notes.
//!
//! Start makes the next tick beat one. Without a Start (a device that only
//! ever sends clock, or one that was started before the mode was switched)
//! the first tick heard counts as a beat but the one is unknown; the ONE
//! button then names it.
//!
//! The master's Start, Continue and Stop are also counted into the grid's
//! `transport`, from where the MIDI clock output repeats them.
//!
//! A master that is itself slaved to another clock (a groove box behind a
//! clock pedal) hands the clock on but says nothing when its own play
//! button is pressed. Its notes then tell: the first one after a silence
//! is where its pattern begins, the one, and when none come any more it
//! has stopped (`note_on`, `play`).

use std::collections::VecDeque;

use crate::grid::{Command, Grid, State, Transport};

/// Ticks the fit covers: two beats.
const FIT_TICKS: usize = 48;
/// Ticks needed for a tempo when none is known yet (a quarter beat).
const MIN_TICKS: usize = 6;
/// No tick for this long and the clock is gone (seconds).
pub const SILENCE_S: f64 = 1.0;
/// The most a beat may move per tick while running (seconds): the fit's
/// noise (USB delivers ticks in bursts) must not become audible.
const MAX_SLEW: f64 = 0.0005;
/// How much of the fitted period is taken over per tick.
const PERIOD_BLEND: f64 = 0.1;
/// A move of the fit this far from the grid is a jump (restart, doubled
/// clock detected), not jitter: snap instead of slewing.
const SNAP_S: f64 = 0.03;
/// Two ticks closer than this are never two real ticks (that would be
/// over 800 bpm): a device that sends every clock byte twice.
const DUP_GAP: f64 = 0.003;
/// Two equal transport messages closer than this are one message that
/// came twice (seconds).
const DUP_CMD_GAP: f64 = 0.02;
/// Gaps looked at to decide whether the ticks come doubled.
const PAIR_HISTORY: usize = 32;
/// Of the `PAIR_HISTORY / 2` gaps that are short in a doubled clock, this
/// many must be: now and then a copy comes late.
const PAIR_MIN: usize = 12;
/// A master followed by its notes has stopped when none came for this much
/// longer than the longest pause of its pattern so far (beats).
const NOTE_MARGIN: f64 = 2.0 / 24.0;
/// No note for a bar and this much more (beats): whatever its pattern, the
/// master has stopped, and its next note opens a new run.
const NOTE_OVER: f64 = 0.5;
/// A note belongs to the tick before it, or to the one that is due within
/// this part of a tick (the tick's own byte comes first, but the grid is a
/// fit and may run a little late).
const NOTE_EARLY: f64 = 0.25;
/// Tempo range accepted from the input; anything outside is treated as noise.
const PERIOD_MIN: f64 = 60.0 / 400.0;
const PERIOD_MAX: f64 = 60.0 / 20.0;

/// What the notes of a master without a transport say about it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Notes {
    /// None for so long that the next one opens a new run, or none ever.
    Silent,
    /// They are coming: the latest note-on and the first of this run.
    Playing { last: f64, first: f64 },
    /// None for longer than the pattern pauses: taken as stopped. A note
    /// that comes soon after all carries the run on.
    Paused { last: f64, first: f64 },
}

pub struct MidiFollower {
    grid: Grid,
    /// Tick index (24 per beat, counted from the last Start or first tick)
    /// and time of the recent ticks, oldest first.
    ticks: VecDeque<(i64, f64)>,
    next_tick: i64,
    /// Ticks while stopped only measure the tempo; they get their own count.
    idle_tick: i64,
    last_tick_t: Option<f64>,
    /// Time of the last tick that was counted (not dropped as a copy).
    kept_t: Option<f64>,
    /// The last tempo measured, so a restart runs from its first tick.
    prior_period: Option<f64>,
    /// A Stop was received and no Start/Continue since.
    stopped: bool,
    /// Tick 0 came right after a Start, so beat 0 is the one.
    started_beat: bool,
    /// RMS residual of the last fit (seconds): how noisy the input is.
    residual: f64,
    /// Whether each of the last gaps was shorter than `DUP_GAP`, oldest first.
    gaps: VecDeque<bool>,
    /// The clock arrives doubled: every second tick is dropped.
    paired: bool,
    /// The master's transport messages, handed on with the grid.
    transport: Transport,
    /// The last transport message counted and when it came.
    last_cmd: Option<(Command, f64)>,
    /// Take a master's notes for its transport while it sends none.
    follow_notes: bool,
    notes: Notes,
    /// The longest pause between two notes of a run so far (beats); `None`
    /// until a run has lasted a bar.
    gap_max: Option<f64>,
    /// The same within the current run.
    run_gap: f64,
    /// Counts the times the master began or ceased to play, by its
    /// transport messages or by its notes, and which it was the last time.
    play: (u32, bool),
}

impl MidiFollower {
    pub fn new(bar_len: u32) -> Self {
        Self {
            grid: Grid { bar_len: bar_len.max(1), confidence: 1.0, ..Grid::default() },
            ticks: VecDeque::with_capacity(FIT_TICKS + 1),
            next_tick: 0,
            idle_tick: 0,
            last_tick_t: None,
            kept_t: None,
            prior_period: None,
            stopped: false,
            started_beat: false,
            residual: 0.0,
            gaps: VecDeque::with_capacity(PAIR_HISTORY + 1),
            paired: false,
            transport: Transport::default(),
            last_cmd: None,
            follow_notes: true,
            notes: Notes::Silent,
            gap_max: None,
            run_gap: 0.0,
            play: (0, false),
        }
    }

    /// Whether the notes of a master that sends no Start and Stop are taken
    /// for its transport (they are unless this says no).
    pub fn follow_notes(mut self, on: bool) -> Self {
        self.follow_notes = on;
        self
    }

    pub fn grid(&self) -> Grid {
        Grid { transport: Some(self.transport), ..self.grid }
    }

    /// How often the master began or ceased to play so far, and whether it
    /// plays now: by its Start, Continue and Stop (equal ones that came
    /// twice counted once) or, for a master that sends none, by its notes.
    /// `(0, false)` until the first.
    pub fn play(&self) -> (u32, bool) {
        self.play
    }

    fn set_play(&mut self, play: bool) {
        self.play = (self.play.0.wrapping_add(1), play);
    }

    /// A note-on of the master at monotonic time `t`. While the master has
    /// sent no transport message, its notes stand in for them: the first
    /// one after a silence of more than a bar is step one of its pattern,
    /// so the tick it came with becomes tick 0 of beat 0, the one, as after
    /// a Start. Returns whether the grid changed.
    pub fn note_on(&mut self, t: f64) -> bool {
        if !self.follow_notes || self.transport.last.is_some() || !self.grid.running {
            return false;
        }
        let period = self.grid.period;
        match self.notes {
            Notes::Playing { last, first } => {
                let gap = (t - last) / period;
                self.run_gap = self.run_gap.max(gap);
                match self.gap_max {
                    Some(g) => self.gap_max = Some(g.max(gap)),
                    // After a bar the pattern has shown how it pauses.
                    None if (t - first) / period >= self.grid.bar_len as f64 => self.gap_max = Some(self.run_gap),
                    None => {}
                }
                self.notes = Notes::Playing { last: t, first };
                false
            }
            Notes::Paused { last, first } => {
                // It had not stopped: its pattern pauses longer than known.
                let gap = (t - last) / period;
                self.run_gap = self.run_gap.max(gap);
                self.gap_max = Some(self.gap_max.map_or(gap, |g| g.max(gap)));
                self.notes = Notes::Playing { last: t, first };
                self.set_play(true);
                false
            }
            Notes::Silent => {
                self.notes = Notes::Playing { last: t, first: t };
                self.run_gap = 0.0;
                self.set_play(true);
                self.anchor(t);
                true
            }
        }
    }

    /// The tick the note at `t` came with becomes tick 0 of beat 0, the
    /// one. The ticks stay where they are in time and are only counted
    /// anew, in a new epoch, so that phrases begin there.
    fn anchor(&mut self, t: f64) {
        let dt = self.grid.period / 24.0;
        let rel = ((t - self.grid.t0) / dt + NOTE_EARLY).floor() as i64;
        let k = self.grid.n0 * 24 + rel;
        for (j, _) in self.ticks.iter_mut() {
            *j -= k;
        }
        self.next_tick -= k;
        // The master's clock has been running all along: the clock output
        // carries on with the tick that is due, whatever its number.
        self.transport.first_tick = (self.transport.first_tick - k).min(-25);
        self.grid.t0 += rel as f64 * dt;
        self.grid.n0 = 0;
        self.grid.downbeat = 0;
        self.grid.downbeat_known = true;
        self.grid.epoch = self.grid.epoch.wrapping_add(1);
        self.started_beat = true;
    }

    /// Called with every clock byte: have the notes ceased?
    fn notes_tick(&mut self, t: f64) {
        let over = self.grid.bar_len as f64 + NOTE_OVER;
        match self.notes {
            Notes::Playing { last, first } => {
                let silence = (t - last) / self.grid.period;
                let limit = self.gap_max.map_or(over, |g| (g + NOTE_MARGIN).min(over));
                if silence > limit {
                    self.notes = if silence > over { Notes::Silent } else { Notes::Paused { last, first } };
                    self.set_play(false);
                }
            }
            Notes::Paused { last, .. } if (t - last) / self.grid.period > over => self.notes = Notes::Silent,
            _ => {}
        }
    }

    /// RMS of the last fit's residuals in seconds: the input's own jitter.
    pub fn residual_s(&self) -> f64 {
        self.residual
    }

    /// A clock is arriving (a tick within `SILENCE_S` of `now`).
    pub fn alive(&self, now: f64) -> bool {
        self.last_tick_t.is_some_and(|t| now - t < SILENCE_S)
    }

    /// MIDI Start (0xFA) at monotonic time `t`: the next tick is tick 0 of
    /// beat 0, the one. Returns whether the grid changed, like `cont` and `stop`.
    pub fn start(&mut self, t: f64) -> bool {
        if !self.command(Command::Start, t) {
            return false;
        }
        self.stopped = false;
        self.ticks.clear();
        self.next_tick = 0;
        self.last_tick_t = None;
        self.kept_t = None;
        self.started_beat = true;
        self.transport.first_tick = 0;
        // The grid restarts on the first tick; until then keep it stopped so
        // that no tick of the old count goes out after the Start.
        self.set_running(false);
        true
    }

    /// MIDI Continue (0xFB): ticks resume where they stopped.
    pub fn cont(&mut self, t: f64) -> bool {
        if !self.command(Command::Continue, t) {
            return false;
        }
        self.stopped = false;
        self.ticks.clear();
        self.last_tick_t = None;
        self.kept_t = None;
        self.transport.first_tick = self.next_tick;
        true
    }

    /// MIDI Stop (0xFC).
    pub fn stop(&mut self, t: f64) -> bool {
        if !self.command(Command::Stop, t) {
            return false;
        }
        self.stopped = true;
        self.ticks.clear();
        self.idle_tick = 0;
        self.set_running(false);
        true
    }

    /// Count a transport message of the master. False for the second of two
    /// equal messages closer than `DUP_CMD_GAP`: a device that sends every
    /// byte twice still starts and stops its slaves once.
    fn command(&mut self, c: Command, t: f64) -> bool {
        if self.last_cmd.is_some_and(|(c0, t0)| c0 == c && (t - t0).abs() < DUP_CMD_GAP) {
            return false;
        }
        self.last_cmd = Some((c, t));
        self.transport.seq = self.transport.seq.wrapping_add(1);
        self.transport.last = Some(c);
        // A master with a transport of its own: no more guessing from notes.
        self.notes = Notes::Silent;
        self.set_play(c != Command::Stop);
        true
    }

    /// The clock is heard doubled (every byte twice) and is being halved.
    pub fn paired(&self) -> bool {
        self.paired
    }

    /// MIDI Clock (0xF8) at monotonic time `t`. Returns whether the grid changed.
    pub fn tick(&mut self, t: f64) -> bool {
        self.notes_tick(t);
        if let Some(last) = self.last_tick_t {
            let gap = t - last;
            // Doubled clock: every second gap is near zero, and always the
            // same second. Decided over `PAIR_HISTORY` gaps so that USB
            // delivering a few ticks in one burst does not look like it.
            let short = gap < DUP_GAP;
            self.gaps.push_back(short);
            while self.gaps.len() > PAIR_HISTORY {
                self.gaps.pop_front();
            }
            if self.gaps.len() == PAIR_HISTORY {
                let shorts = |from: usize| self.gaps.iter().skip(from).step_by(2).filter(|&&g| g).count();
                let (even, odd) = (shorts(0), shorts(1));
                let alternating = even.max(odd) >= PAIR_MIN && even.min(odd) == 0;
                let none_short = even + odd == 0;
                if alternating && !self.paired {
                    // Half of the ticks counted so far were duplicates.
                    self.paired = true;
                    self.next_tick = self.next_tick.div_euclid(2);
                    self.transport.first_tick = self.transport.first_tick.div_euclid(2);
                    self.idle_tick = 0;
                    self.ticks.clear();
                    self.prior_period = self.prior_period.map(|p| p * 2.0);
                } else if none_short && self.paired {
                    self.paired = false;
                    self.ticks.clear();
                    self.prior_period = self.prior_period.map(|p| p / 2.0);
                }
            }
            // The copy of a doubled tick usually follows within a
            // millisecond, but a sender busy with notes holds it back by
            // several: whatever comes within half a tick of the tick
            // counted last is its copy, not a tick of its own.
            let copy = short || matches!((self.kept_t, self.prior_period), (Some(k), Some(p)) if t - k < p / 48.0);
            if self.paired && copy {
                self.last_tick_t = Some(t);
                return false;
            }
            if gap >= SILENCE_S && !self.stopped {
                // The clock was gone; this is a fresh start of unknown phase.
                self.notes = Notes::Silent;
                self.ticks.clear();
                self.next_tick = 0;
                self.transport.first_tick = 0;
                self.started_beat = false;
                self.grid.downbeat_known = false;
            } else if gap >= SILENCE_S || gap > PERIOD_MAX / 24.0 || gap < 0.0 {
                self.ticks.clear();
            }
        }
        self.last_tick_t = Some(t);
        self.kept_t = Some(t);
        let k = if self.stopped {
            self.idle_tick += 1;
            self.idle_tick - 1
        } else {
            self.next_tick += 1;
            self.next_tick - 1
        };
        self.ticks.push_back((k, t));
        while self.ticks.len() > FIT_TICKS {
            self.ticks.pop_front();
        }
        let fit = self.fit();
        if let Some((p, _, r)) = fit {
            self.residual = r;
            if (PERIOD_MIN..=PERIOD_MAX).contains(&p) {
                self.prior_period = Some(p);
            }
        }
        if self.stopped {
            return false;
        }
        let (period, t_at_k) = match fit {
            Some((p, t_fit, _)) if (PERIOD_MIN..=PERIOD_MAX).contains(&p) => (p, t_fit),
            // Too few ticks since the (re)start: run from this tick at the
            // last known tempo rather than half a beat late.
            _ if self.ticks.len() == 1 && self.prior_period.is_some() => (self.prior_period.unwrap_or(0.5), t),
            _ => return false,
        };
        // The fit gives the time of tick k; the beat holding it is the grid's reference.
        let beat = k.div_euclid(24);
        let m = k.rem_euclid(24);
        let t_beat = t_at_k - m as f64 / 24.0 * period;
        let was_running = self.grid.running;
        let t_cur = self.grid.beat_time(beat);
        if was_running && (t_beat - t_cur).abs() < SNAP_S && (period / self.grid.period - 1.0).abs() < 0.1 {
            // Running: move towards the fit, never jump. Re-anchor at the
            // same beat first so the slew is measured on one beat.
            self.grid.n0 = beat;
            self.grid.t0 = t_cur + (t_beat - t_cur).clamp(-MAX_SLEW, MAX_SLEW);
            self.grid.period += PERIOD_BLEND * (period - self.grid.period);
        } else {
            self.grid.period = period;
            self.grid.t0 = t_beat;
            self.grid.n0 = beat;
        }
        if !was_running {
            self.grid.epoch = self.grid.epoch.wrapping_add(1);
            self.grid.running = true;
            if self.started_beat {
                self.grid.downbeat = 0;
                self.grid.downbeat_known = true;
            }
        }
        self.grid.state = State::Running;
        true
    }

    /// Nothing arrived for a while; call every few ms. Returns whether the grid changed.
    pub fn idle(&mut self, now: f64) -> bool {
        if self.grid.running && !self.alive(now) {
            self.ticks.clear();
            self.notes = Notes::Silent;
            return self.set_running(false);
        }
        false
    }

    /// The ONE button: the beat nearest `t` is beat one. With a device that
    /// never sends Start the beat boundaries themselves are a guess, so the
    /// tick nearest `t` becomes a beat boundary too.
    pub fn set_one(&mut self, t: f64) -> bool {
        if !self.grid.running {
            return false;
        }
        if self.started_beat {
            let (n, _) = self.grid.nearest_beat(t);
            self.grid.downbeat = n.rem_euclid(self.grid.bar_len.max(1) as i64) as u32;
            self.grid.downbeat_known = true;
            return true;
        }
        // Renumber the ticks so that the one nearest `t` is tick 0 of a beat
        // that is the one. `n0` stays, so consumers see no jump in the count.
        let tick_dt = self.grid.period / 24.0;
        let k_near = ((t - self.grid.t0) / tick_dt).round() as i64 + self.grid.n0 * 24;
        let shift = k_near.rem_euclid(24);
        if shift != 0 {
            for (k, _) in self.ticks.iter_mut() {
                *k -= shift;
            }
            self.next_tick -= shift;
            self.grid.t0 += shift as f64 * tick_dt;
        }
        let n_one = (k_near - shift).div_euclid(24);
        self.grid.downbeat = n_one.rem_euclid(self.grid.bar_len.max(1) as i64) as u32;
        self.grid.downbeat_known = true;
        self.started_beat = true;
        true
    }

    fn set_running(&mut self, run: bool) -> bool {
        if self.grid.running == run {
            return false;
        }
        self.grid.running = run;
        self.grid.state = if run { State::Running } else { State::Stopped };
        true
    }

    /// Least squares over the recent ticks: (seconds per beat, fitted time of
    /// the newest tick, RMS residual in seconds).
    fn fit(&self) -> Option<(f64, f64, f64)> {
        let n = self.ticks.len();
        if n < MIN_TICKS {
            return None;
        }
        let (k0, t0) = self.ticks[0];
        let mut sx = 0.0;
        let mut sy = 0.0;
        let mut sxx = 0.0;
        let mut sxy = 0.0;
        for &(k, t) in &self.ticks {
            let x = (k - k0) as f64;
            let y = t - t0;
            sx += x;
            sy += y;
            sxx += x * x;
            sxy += x * y;
        }
        let nf = n as f64;
        let den = nf * sxx - sx * sx;
        if den <= 0.0 {
            return None;
        }
        let slope = (nf * sxy - sx * sy) / den;
        let icpt = (sy - slope * sx) / nf;
        let (k_last, _) = self.ticks[n - 1];
        let ss: f64 = self
            .ticks
            .iter()
            .map(|&(k, t)| {
                let r = (t - t0) - (icpt + slope * (k - k0) as f64);
                r * r
            })
            .sum();
        Some((slope * 24.0, t0 + icpt + slope * (k_last - k0) as f64, (ss / nf).sqrt()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` ticks from `from` at `period` per beat, each up to `jitter` late. Returns the next tick's time.
    fn run_ticks(f: &mut MidiFollower, from: f64, n: usize, period: f64, jitter: f64) -> f64 {
        let mut seed = 7u64;
        let mut t = from;
        for _ in 0..n {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let j = ((seed >> 33) as f64 / (1u64 << 31) as f64) * jitter;
            f.tick(t + j);
            t += period / 24.0;
        }
        t
    }

    #[test]
    fn follows_a_started_clock_with_the_one_on_start() {
        let mut f = MidiFollower::new(4);
        assert!(!f.grid().running);
        f.start(10.0);
        let p = 60.0 / 120.0;
        run_ticks(&mut f, 10.0, 96, p, 0.002);
        let g = f.grid();
        assert!(g.running && g.downbeat_known);
        assert!((g.bpm() - 120.0).abs() < 0.5, "bpm {}", g.bpm());
        // tick 0 at 10.0 is beat 0, the one; USB lateness shows as a small positive bias
        let (n, err) = g.nearest_beat(10.0);
        assert_eq!(n, 0);
        assert!(err.abs() < 0.003, "err {err}");
        assert!(g.is_downbeat(0) && g.is_downbeat(4) && !g.is_downbeat(2));
    }

    #[test]
    fn runs_from_the_first_tick_once_a_tempo_is_known() {
        let mut f = MidiFollower::new(4);
        f.start(0.0);
        let p = 0.5;
        let t = run_ticks(&mut f, 0.0, 48, p, 0.0);
        f.stop(t);
        f.start(t + 3.0);
        assert!(!f.grid().running);
        assert!(f.tick(t + 3.0), "the first tick after a restart runs the clock");
        let g = f.grid();
        assert!(g.running && g.downbeat_known);
        assert_eq!(g.n0, 0);
        assert!((g.beat_time(0) - (t + 3.0)).abs() < 1e-9);
        assert!((g.period - p).abs() < 1e-6);
    }

    #[test]
    fn stop_and_continue() {
        let mut f = MidiFollower::new(4);
        f.start(0.0);
        let p = 0.5;
        let t = run_ticks(&mut f, 0.0, 48, p, 0.0);
        assert!(f.stop(t));
        assert!(!f.grid().running);
        let t2 = run_ticks(&mut f, t + 2.0, 24, p, 0.0);
        assert!(!f.grid().running, "ticks while stopped do not run the clock");
        f.cont(t2);
        run_ticks(&mut f, t2, 24, p, 0.0);
        let g = f.grid();
        assert!(g.running && g.downbeat_known);
        // 48 ticks before the Stop: the clock continues at beat 2
        assert!((g.beat_time(2) - t2).abs() < 1e-6, "beat 2 at {} not {}", g.beat_time(2), t2);
    }

    #[test]
    fn transport_messages_are_handed_on_with_the_grid() {
        let mut f = MidiFollower::new(4);
        let p = 0.5;
        // clock only: a transport, but nothing said yet
        let t = run_ticks(&mut f, 0.0, 30, p, 0.0);
        assert!(f.grid().running);
        assert_eq!(f.grid().transport, Some(Transport { seq: 0, last: None, first_tick: 0 }));
        // Start while the clock runs: reported even though the grid was not stopped by it first
        assert!(f.start(t));
        let g = f.grid();
        assert!(!g.running);
        assert_eq!(g.transport, Some(Transport { seq: 1, last: Some(Command::Start), first_tick: 0 }));
        let t = run_ticks(&mut f, t, 30, p, 0.0);
        assert!(f.stop(t));
        assert_eq!(f.grid().transport.unwrap().last, Some(Command::Stop));
        // the master keeps sending clock while stopped: no change
        let t = run_ticks(&mut f, t, 24, p, 0.0);
        assert!(!f.grid().running);
        // Continue: the clock resumes with tick 30
        assert!(f.cont(t));
        assert!(f.tick(t));
        let g = f.grid();
        assert!(g.running);
        assert_eq!(g.transport, Some(Transport { seq: 3, last: Some(Command::Continue), first_tick: 30 }));
        assert!((g.tick_time(1, 6) - t).abs() < 1e-9, "tick 30 is tick 6 of beat 1");
    }

    #[test]
    fn a_doubled_transport_message_counts_once() {
        let mut f = MidiFollower::new(4);
        assert!(f.start(1.0));
        assert!(!f.start(1.0005));
        f.tick(1.001);
        assert_eq!(f.grid().transport.unwrap().seq, 1);
        assert!(f.stop(2.0));
        assert!(!f.stop(2.0005));
        assert_eq!(f.grid().transport.unwrap().seq, 2);
        // the same message again later is a new one
        assert!(f.stop(2.5));
        assert!(f.start(3.0));
        assert_eq!(f.grid().transport.unwrap().seq, 4);
    }

    #[test]
    fn a_clock_only_device_runs_on_its_ticks_and_one_can_be_set() {
        let mut f = MidiFollower::new(4);
        let p = 60.0 / 100.0;
        let t = run_ticks(&mut f, 5.0, 60, p, 0.001);
        let g = f.grid();
        assert!(g.running && !g.downbeat_known);
        assert!((g.bpm() - 100.0).abs() < 0.5);
        // press ONE 5 ticks after a beat boundary: beats move onto that tick
        let press = 5.0 + 36.0 * p / 24.0 + 5.0 * p / 24.0;
        assert!(f.set_one(press));
        let g = f.grid();
        let (n, err) = g.nearest_beat(press);
        assert!(err.abs() < 0.005, "err {err}");
        assert!(g.downbeat_known && g.is_downbeat(n));
        // later ticks keep that phase
        run_ticks(&mut f, t, 48, p, 0.001);
        let g2 = f.grid();
        assert!((g2.nearest_beat(press).1).abs() < 0.005);
        assert!(g2.is_downbeat(n));
    }

    #[test]
    fn silence_stops_the_clock_and_a_tempo_change_is_followed() {
        let mut f = MidiFollower::new(4);
        f.start(0.0);
        let t = run_ticks(&mut f, 0.0, 48, 0.5, 0.0);
        assert!(f.grid().running);
        assert!(!f.idle(t + 0.5));
        assert!(f.idle(t + 1.5));
        assert!(!f.grid().running);
        // back, faster, without a Start: runs, the one unknown
        run_ticks(&mut f, t + 2.0, 72, 60.0 / 140.0, 0.001);
        let g = f.grid();
        assert!(g.running && !g.downbeat_known);
        assert!((g.bpm() - 140.0).abs() < 1.0, "bpm {}", g.bpm());
    }

    #[test]
    fn ticks_arriving_in_bursts_give_a_steady_grid() {
        // USB holds every third tick back until the next one, so two ticks
        // arrive 0.5 ms apart now and then. The grid must not wobble; it
        // may sit a constant third of a tick late (a latency that the
        // lead settings absorb). Not a strict alternation, so not a
        // doubled clock.
        let mut f = MidiFollower::new(4);
        f.start(0.0);
        let p = 60.0 / 176.0;
        let dt = p / 24.0;
        let mut worst_move: f64 = 0.0;
        let mut errs = Vec::new();
        for k in 0..480i64 {
            let t = if k % 3 == 0 { (k + 1) as f64 * dt } else if k % 3 == 1 { k as f64 * dt + 0.0005 } else { k as f64 * dt };
            let before = f.grid();
            f.tick(t);
            let g = f.grid();
            if k >= 96 {
                if before.running {
                    worst_move = worst_move.max((g.beat_time(g.n0) - before.beat_time(g.n0)).abs());
                }
                let n = k / 24;
                errs.push(g.beat_time(n) - n as f64 * p);
            }
        }
        assert!(!f.paired());
        let (lo, hi) = errs.iter().fold((f64::MAX, f64::MIN), |(lo, hi), &e| (lo.min(e), hi.max(e)));
        assert!(worst_move <= MAX_SLEW + 1e-9, "a beat moved by {worst_move}");
        assert!(hi - lo < 0.0015, "beats wobble by {} ms", (hi - lo) * 1000.0);
        let mean = errs.iter().sum::<f64>() / errs.len() as f64;
        assert!((mean - dt / 3.0).abs() < 0.002, "offset {} ms, expected about a third of a tick", mean * 1000.0);
        assert!((f.grid().bpm() - 176.0).abs() < 0.5, "bpm {}", f.grid().bpm());
    }

    #[test]
    fn a_doubled_clock_is_halved() {
        // Every clock byte twice, 0.5 ms apart: 48 ticks per beat at 88 bpm.
        let mut f = MidiFollower::new(4);
        f.start(0.0);
        let p = 60.0 / 88.0;
        let dt = p / 24.0;
        for k in 0..(24 * 16) {
            let t = k as f64 * dt;
            f.tick(t);
            f.tick(t + 0.0005);
        }
        assert!(f.paired());
        let g = f.grid();
        assert!((g.bpm() - 88.0).abs() < 0.5, "bpm {}", g.bpm());
        // beat 8 was at tick 8*24, i.e. t = 8 p
        let (n, err) = g.nearest_beat(8.0 * p);
        assert_eq!(n, 8, "beat numbering after the halving");
        assert!(err.abs() < 0.003, "err {err}");
        assert!(g.downbeat_known && g.is_downbeat(8));
    }

    #[test]
    fn a_late_copy_of_a_doubled_tick_is_not_a_tick() {
        // As heard from the studio's clock source: every tick twice, the
        // copy half a millisecond behind, but 3 to 6 ms behind whenever the
        // sender is busy with notes. The copies must not be counted.
        let mut f = MidiFollower::new(4);
        f.start(0.0);
        let p = 60.0 / 94.0;
        let dt = p / 24.0;
        let mut worst: f64 = 0.0;
        for k in 0..(24 * 64) {
            let t = k as f64 * dt;
            f.tick(t);
            let late = if k % 7 == 3 { 0.003 + (k % 4) as f64 * 0.001 } else { 0.0005 };
            f.tick(t + late);
            if k >= 24 * 8 {
                let g = f.grid();
                let n = k / 24;
                worst = worst.max((g.beat_time(n) - n as f64 * p).abs());
            }
        }
        assert!(f.paired());
        let g = f.grid();
        assert!((g.bpm() - 94.0).abs() < 0.2, "bpm {}", g.bpm());
        assert!(worst < 0.002, "a beat was off by {} ms", worst * 1000.0);
        let (n, err) = g.nearest_beat(60.0 * p);
        assert_eq!(n, 60, "beat numbering drifted");
        assert!(err.abs() < 0.002, "err {err}");
        assert!(g.is_downbeat(60));
    }

    /// A master as on the studio's cable: slaved to a clock pedal, it sends
    /// every clock byte twice and no Start or Stop. `notes` are the ticks
    /// (from 0) on which it plays a note, 3 ms after the tick's own bytes.
    /// Returns the follower's `play` after every tick.
    fn slaved_master(f: &mut MidiFollower, p: f64, ticks: std::ops::Range<i64>, notes: &[i64]) -> Vec<(u32, bool)> {
        let dt = p / 24.0;
        let mut out = Vec::new();
        for k in ticks {
            let t = 100.0 + k as f64 * dt;
            f.tick(t);
            f.tick(t + 0.0005);
            if notes.contains(&k) {
                f.note_on(t + 0.003);
                f.note_on(t + 0.004); // two drums at once
            }
            out.push(f.play());
        }
        out
    }

    #[test]
    fn a_master_without_a_transport_is_followed_by_its_notes() {
        let p = 60.0 / 98.5;
        let dt = p / 24.0;
        let at = |k: i64| 100.0 + k as f64 * dt;
        let mut f = MidiFollower::new(4);
        // Its clock runs for a while before it plays: the beats are a guess.
        let play = slaved_master(&mut f, p, 0..500, &[]);
        assert!(f.paired() && f.grid().running && !f.grid().downbeat_known);
        assert!(play.iter().all(|&x| x == (0, false)), "nothing said yet");
        let before = f.grid();
        // Play is pressed between two beats of that guess: a note on every
        // beat of its own from tick 507 on, for three bars.
        let notes: Vec<i64> = (0..12).map(|b| 507 + b * 24).collect();
        let play = slaved_master(&mut f, p, 500..507 + 12 * 24, &notes);
        assert_eq!(play[6], (0, false));
        assert_eq!(play[7], (1, true), "the first note starts it");
        assert!(play[7..].iter().all(|&x| x == (1, true)), "and it plays on: {:?}", f.play());
        let g = f.grid();
        assert_ne!(g.epoch, before.epoch, "a new run");
        assert!(g.running && g.downbeat_known && g.is_downbeat(0) && g.is_downbeat(4) && !g.is_downbeat(1));
        // the tick of the first note is beat 0, and the beats stay there
        for n in [0i64, 1, 5, 11] {
            let err = g.beat_time(n) - at(507 + n * 24);
            assert!(err.abs() < 0.0015, "beat {n} off by {} ms", err * 1000.0);
        }
        assert!((g.bpm() - 98.5).abs() < 0.2, "bpm {}", g.bpm());
        // the ticks themselves did not move: the clock output carries on
        let tr = g.transport.unwrap();
        assert!(tr.last.is_none() && tr.seq == 0, "no transport message is made up");
        assert!(tr.first_tick < -24);
        // It stops after the note of beat 11. That is known when the note of
        // beat 12 has not come, a little after its tick.
        let end = 507 + 12 * 24;
        let play = slaved_master(&mut f, p, end..end + 200, &[]);
        let stopped = play.iter().position(|&x| x == (2, false)).expect("the notes ceased");
        assert!((1..=3).contains(&stopped), "known {stopped} ticks after the missing note");
        assert!(play[stopped..].iter().all(|&x| x == (2, false)));
        assert_eq!(f.grid().epoch, g.epoch, "the clock runs on as it was");
        // Started again somewhere else, two bars and a bit later: the one moves there.
        let again = end + 200 + 5;
        let notes: Vec<i64> = (0..4).map(|b| again + b * 24).collect();
        let play = slaved_master(&mut f, p, end + 200..again + 96, &notes);
        assert_eq!(play[4], (2, false));
        assert_eq!(play[5], (3, true));
        let g2 = f.grid();
        assert_ne!(g2.epoch, g.epoch);
        let err = g2.beat_time(2) - at(again + 48);
        assert!(err.abs() < 0.0015, "beat off by {} ms", err * 1000.0);
        assert!(g2.is_downbeat(0));
    }

    #[test]
    fn a_pattern_with_longer_pauses_is_learned_not_restarted() {
        let p = 0.5;
        let mut f = MidiFollower::new(4);
        slaved_master(&mut f, p, 0..200, &[]);
        // Two bars with a note on every beat, then the pattern changes to
        // a note every other beat.
        let mut notes: Vec<i64> = (0..8).map(|b| 200 + b * 24).collect();
        notes.extend((0..8).map(|b| 200 + 8 * 24 + b * 48));
        let end = 200 + 8 * 24 + 8 * 48;
        let play = slaved_master(&mut f, p, 200..end, &notes);
        let epoch = f.grid().epoch;
        // one false alarm at the first long pause, taken back by the next
        // note without moving the one; none after that
        let changes: Vec<(u32, bool)> = play.windows(2).filter(|w| w[0] != w[1]).map(|w| w[1]).collect();
        assert_eq!(play[0], (1, true));
        assert_eq!(changes, [(2, false), (3, true)], "{changes:?}");
        let g = f.grid();
        assert_eq!(g.epoch, epoch);
        assert!((g.beat_time(8) - (100.0 + (200 + 8 * 24) as f64 * p / 24.0)).abs() < 0.0015, "the one stays");
        // now a stop is known when the note after the longer pause is missing
        let play = slaved_master(&mut f, p, end..end + 120, &[]);
        let stopped = play.iter().position(|&x| x == (4, false)).expect("the notes ceased");
        assert!((1..=3).contains(&stopped), "{stopped}");
    }

    #[test]
    fn a_stop_in_the_first_bar_is_known_after_a_bar() {
        let p = 0.5;
        let mut f = MidiFollower::new(4);
        slaved_master(&mut f, p, 0..100, &[]);
        let play = slaved_master(&mut f, p, 100..400, &[100, 124]);
        assert_eq!(play[0], (1, true));
        let stopped = play.iter().position(|&x| x == (2, false)).expect("the notes ceased");
        // four and a half beats after the last note, whatever the pattern
        assert!((24 + 108..=24 + 110).contains(&stopped), "{stopped}");
    }

    #[test]
    fn a_master_with_a_transport_is_not_second_guessed() {
        let p = 0.5;
        let mut f = MidiFollower::new(4);
        // notes before, during and after: only its Start and Stop count
        f.start(99.99);
        assert_eq!(f.play(), (1, true));
        let play = slaved_master(&mut f, p, 0..300, &[10, 34, 250]);
        assert!(play.iter().all(|&x| x == (1, true)));
        let g = f.grid();
        assert!((g.beat_time(0) - 100.0).abs() < 0.002, "the one is where Start put it");
        f.stop(200.0);
        f.stop(200.0005);
        assert_eq!(f.play(), (2, false));
        assert!(!f.note_on(200.1));
        assert_eq!(f.play(), (2, false));
        f.cont(201.0);
        assert_eq!(f.play(), (3, true));
        // and notes can be left out of it by the configuration
        let mut f = MidiFollower::new(4).follow_notes(false);
        let play = slaved_master(&mut f, p, 0..300, &[100, 124, 148]);
        assert!(play.iter().all(|&x| x == (0, false)));
        assert!(!f.grid().downbeat_known);
    }

    #[test]
    fn jitter_does_not_shake_the_grid() {
        let mut f = MidiFollower::new(4);
        f.start(0.0);
        let p = 0.5;
        run_ticks(&mut f, 0.0, 48, p, 0.004);
        let mut worst: f64 = 0.0;
        let mut t = 48.0 * p / 24.0;
        for i in 48..192 {
            let j = if i % 3 == 0 { 0.004 } else { 0.0 };
            f.tick(t + j);
            let g = f.grid();
            let n = i / 24;
            worst = worst.max((g.beat_time(n) - n as f64 * p).abs());
            t += p / 24.0;
        }
        assert!(worst < 0.003, "grid moved by {worst}");
    }
}
