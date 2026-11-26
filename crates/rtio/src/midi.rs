//! MIDI output and input, a parser that cuts an input's byte stream into
//! messages, and a monitor that remembers what went over a port lately for
//! the screen. The output has two backends behind one type:
//!
//! * ALSA rawmidi (`hw:...`), the shortest path to a USB endpoint. This is
//!   what runs on the Pi.
//! * An ALSA sequencer client with one output port (`virtual` or
//!   `virtual:NAME`). Other programs on the same machine (Bitwig, a2jmidid,
//!   `aseqdump`) see the port and can subscribe to it, so the simulator can
//!   drive real synths without any hardware.

use alsa::rawmidi::Rawmidi;
use alsa::seq::{self, Seq};
use alsa::Direction;
use anyhow::{Context, Result};
use std::ffi::CString;
use std::io::Write;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;

pub const CLOCK: u8 = 0xF8;
pub const START: u8 = 0xFA;
pub const CONTINUE: u8 = 0xFB;
pub const STOP: u8 = 0xFC;

/// Client name used by `virtual` without an explicit name.
pub const DEFAULT_VIRTUAL_NAME: &str = "midi-clock";

enum Backend {
    Raw(Rawmidi),
    Seq { seq: Seq, port: i32 },
}

/// Shared by the clock thread and the sequencer thread; every message is
/// written under a short lock so bytes of different messages never interleave.
pub struct MidiOut {
    backend: Mutex<Backend>,
    name: String,
    /// Everything that was written, for the screen.
    monitor: Monitor,
}

impl MidiOut {
    /// Open a rawmidi output such as `hw:1,0,0` or `hw:CARD=US2x2,0,0`, or
    /// create an ALSA sequencer port with `virtual` / `virtual:NAME`.
    pub fn open(name: &str) -> Result<Self> {
        if let Some(rest) = name.strip_prefix("virtual") {
            let client = match rest.strip_prefix(':') {
                Some(n) if !n.is_empty() => n,
                _ if rest.is_empty() => DEFAULT_VIRTUAL_NAME,
                _ => anyhow::bail!("MIDI output must be hw:..., virtual or virtual:NAME, got {name}"),
            };
            return Self::open_virtual(client);
        }
        let rm = Rawmidi::new(name, Direction::Playback, false)
            .with_context(|| format!("opening MIDI output {name}"))?;
        Ok(Self { backend: Mutex::new(Backend::Raw(rm)), name: name.to_string(), monitor: Monitor::new() })
    }

    /// Create an ALSA sequencer client called `client` with one output port
    /// called `out`. Shows up in `aconnect -o` and in DAWs as `client:out`.
    pub fn open_virtual(client: &str) -> Result<Self> {
        let seq = Seq::open(None, Some(Direction::Playback), false).context("opening ALSA sequencer")?;
        let cname = CString::new(client).context("client name")?;
        seq.set_client_name(&cname).context("naming ALSA sequencer client")?;
        let port = seq
            .create_simple_port(
                &CString::new("out").unwrap(),
                seq::PortCap::READ | seq::PortCap::SUBS_READ,
                seq::PortType::MIDI_GENERIC | seq::PortType::APPLICATION,
            )
            .context("creating ALSA sequencer port")?;
        let id = seq.client_id().unwrap_or(-1);
        let name = format!("{client}:out ({id}:{port})");
        Ok(Self { backend: Mutex::new(Backend::Seq { seq, port }), name, monitor: Monitor::new() })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// What this output sent lately.
    pub fn monitor(&self) -> &Monitor {
        &self.monitor
    }

    /// Subscribe the sequencer port to a destination, like `aconnect`.
    /// `dest` is `CLIENT:PORT` with numbers, or a client or sound card name
    /// (or a case-insensitive part of one) optionally followed by `:PORT`;
    /// the port must accept writes. Only for `virtual` outputs.
    pub fn connect(&self, dest: &str) -> Result<()> {
        let be = self.backend.lock().unwrap_or_else(|e| e.into_inner());
        let Backend::Seq { seq, port } = &*be else {
            anyhow::bail!("--connect needs a virtual MIDI output");
        };
        let (client_spec, port_spec) = match dest.rsplit_once(':') {
            Some((c, p)) if p.parse::<i32>().is_ok() && !c.is_empty() => (c, p.parse::<i32>().unwrap()),
            _ => (dest, 0),
        };
        let want = client_spec.trim().to_ascii_lowercase();
        let client = match client_spec.trim().parse::<i32>() {
            Ok(id) => id,
            Err(_) => seq::ClientIter::new(seq)
                .find(|c| {
                    // Client name ("Virtual Raw MIDI 5-0") or the card's name ("VirMIDI").
                    c.get_name().is_ok_and(|n| n.to_ascii_lowercase().contains(&want))
                        || c.get_card().ok().filter(|&i| i >= 0).is_some_and(|i| {
                            alsa::Card::new(i).get_name().is_ok_and(|n| n.to_ascii_lowercase().contains(&want))
                        })
                })
                .map(|c| c.get_client())
                .with_context(|| format!("no ALSA sequencer client matching {client_spec:?}"))?,
        };
        let target = seq::PortIter::new(seq, client)
            .find(|p| p.get_port() == port_spec)
            .with_context(|| format!("client {client} has no port {port_spec}"))?;
        if !target.get_capability().contains(seq::PortCap::WRITE | seq::PortCap::SUBS_WRITE) {
            anyhow::bail!("{}:{} is not an input port", client, port_spec);
        }
        let me = seq::Addr { client: seq.client_id()?, port: *port };
        let sub = seq::PortSubscribe::empty()?;
        sub.set_sender(me);
        sub.set_dest(target.addr());
        seq.subscribe_port(&sub).with_context(|| format!("connecting to {client}:{port_spec}"))?;
        Ok(())
    }

    /// Write one complete MIDI message immediately. One byte for a clock
    /// tick, so this is called up to ~100 times per second from the clock
    /// thread. The sequencer backend only knows the messages this program
    /// sends (realtime, note on/off, control change).
    #[inline]
    pub fn send(&self, bytes: &[u8]) -> Result<()> {
        let mut be = self.backend.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *be {
            Backend::Raw(rm) => {
                let mut io = rm.io();
                let mut off = 0;
                while off < bytes.len() {
                    let n = io.write(&bytes[off..]).context("rawmidi write")?;
                    if n == 0 {
                        anyhow::bail!("rawmidi write returned 0 bytes");
                    }
                    off += n;
                }
            }
            Backend::Seq { seq, port } => {
                let mut ev = seq_event(bytes)?;
                ev.set_source(*port);
                ev.set_subs();
                ev.set_direct();
                seq.event_output_direct(&mut ev).context("sequencer event output")?;
            }
        }
        // Still under the lock: the monitor has one writer at a time.
        self.monitor.record(bytes, crate::time::now());
        Ok(())
    }

    pub fn clock(&self) -> Result<()> {
        self.send(&[CLOCK])
    }
    pub fn start(&self) -> Result<()> {
        self.send(&[START])
    }
    pub fn stop(&self) -> Result<()> {
        self.send(&[STOP])
    }
    /// Note On, `channel` 0-based.
    pub fn note_on(&self, channel: u8, note: u8, velocity: u8) -> Result<()> {
        self.send(&[0x90 | (channel & 0x0F), note & 0x7F, velocity & 0x7F])
    }
    pub fn note_off(&self, channel: u8, note: u8) -> Result<()> {
        self.send(&[0x80 | (channel & 0x0F), note & 0x7F, 0])
    }
}

/// Translate one raw MIDI message into an ALSA sequencer event.
fn seq_event(bytes: &[u8]) -> Result<seq::Event<'static>> {
    use seq::EventType as T;
    let ev = match bytes {
        [CLOCK] => seq::Event::new(T::Clock, &seq::EvQueueControl::<()> { queue: 0, value: () }),
        [START] => seq::Event::new(T::Start, &seq::EvQueueControl::<()> { queue: 0, value: () }),
        [CONTINUE] => seq::Event::new(T::Continue, &seq::EvQueueControl::<()> { queue: 0, value: () }),
        [STOP] => seq::Event::new(T::Stop, &seq::EvQueueControl::<()> { queue: 0, value: () }),
        [st, note, vel] if st & 0xF0 == 0x90 || st & 0xF0 == 0x80 => {
            let t = if st & 0xF0 == 0x90 { T::Noteon } else { T::Noteoff };
            seq::Event::new(
                t,
                &seq::EvNote { channel: st & 0x0F, note: *note, velocity: *vel, off_velocity: 0, duration: 0 },
            )
        }
        [st, cc, val] if st & 0xF0 == 0xB0 => seq::Event::new(
            T::Controller,
            &seq::EvCtrl { channel: st & 0x0F, param: *cc as u32, value: *val as i32 },
        ),
        _ => anyhow::bail!("unsupported MIDI message for the sequencer backend: {bytes:02X?}"),
    };
    Ok(ev)
}

/// MIDI input: a rawmidi capture port such as `hw:CARD=US2x2,0,0`. Read
/// with a timeout so the owning thread can notice a stop request.
pub struct MidiIn {
    rm: Rawmidi,
    fds: Vec<libc::pollfd>,
    name: String,
}

impl MidiIn {
    pub fn open(name: &str) -> Result<Self> {
        let rm = Rawmidi::new(name, Direction::Capture, true).with_context(|| format!("opening MIDI input {name}"))?;
        let fds = alsa::poll::Descriptors::get(&rm).context("MIDI input poll descriptors")?;
        Ok(Self { rm, fds, name: name.to_string() })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Wait up to `timeout_ms` for bytes and read what has arrived. Returns
    /// the number of bytes put into `buf`, 0 when the time ran out.
    pub fn read(&mut self, buf: &mut [u8], timeout_ms: i32) -> Result<usize> {
        for fd in self.fds.iter_mut() {
            fd.revents = 0;
        }
        let ready = alsa::poll::poll(&mut self.fds, timeout_ms).context("polling MIDI input")?;
        if ready == 0 {
            return Ok(0);
        }
        let mut io = self.rm.io();
        match std::io::Read::read(&mut io, buf) {
            Ok(n) => Ok(n),
            Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => Ok(0),
            Err(e) => Err(e).context("rawmidi read"),
        }
    }
}

/// Longest System Exclusive message `Parser` hands on, F0 and F7 included.
/// A longer one would hold up the clock ticks that share the cable.
pub const SYSEX_MAX: usize = 64;

/// Cuts the byte stream of a MIDI input into complete messages, so that
/// each can be sent on between the messages of other senders: running
/// status is written out, an unfinished message is dropped. Realtime bytes
/// (0xF8..) may come in the middle of any message and are not handled here.
pub struct Parser {
    buf: [u8; SYSEX_MAX],
    len: usize,
    /// Length of the message being collected.
    need: usize,
    /// Status for data bytes that come without one (running status), 0 = none.
    running: u8,
    sysex: bool,
    /// The SysEx being collected is longer than `SYSEX_MAX`.
    overflow: bool,
}

impl Default for Parser {
    fn default() -> Self {
        Self { buf: [0; SYSEX_MAX], len: 0, need: 0, running: 0, sysex: false, overflow: false }
    }
}

impl Parser {
    /// Take the next byte of the stream. Returns the message it completes.
    pub fn push(&mut self, b: u8) -> Option<&[u8]> {
        match b {
            0xF8..=0xFF => None,
            0xF0 => {
                self.buf[0] = b;
                self.len = 1;
                self.sysex = true;
                self.overflow = false;
                self.running = 0;
                None
            }
            0xF7 => {
                let n = self.len;
                let whole = self.sysex && !self.overflow;
                self.len = 0;
                self.sysex = false;
                if !whole {
                    return None;
                }
                self.buf[n] = b;
                Some(&self.buf[..=n])
            }
            0x80..=0xF6 => {
                // A status byte ends whatever was unfinished, a SysEx too.
                self.sysex = false;
                self.running = if b < 0xF0 { b } else { 0 };
                self.need = match b {
                    0xC0..=0xDF | 0xF1 | 0xF3 => 2,
                    0xF6 => 1,
                    0xF4 | 0xF5 => 0,
                    _ => 3,
                };
                self.buf[0] = b;
                self.len = usize::from(self.need > 1);
                (self.need == 1).then_some(&self.buf[..1])
            }
            _ if self.sysex => {
                if self.len < SYSEX_MAX - 1 {
                    self.buf[self.len] = b;
                    self.len += 1;
                } else {
                    self.overflow = true;
                }
                None
            }
            _ => {
                if self.len == 0 {
                    if self.running == 0 {
                        return None;
                    }
                    self.buf[0] = self.running;
                    self.len = 1;
                }
                self.buf[self.len] = b;
                self.len += 1;
                if self.len < self.need {
                    return None;
                }
                let n = self.len;
                self.len = 0;
                Some(&self.buf[..n])
            }
        }
    }
}

/// Clock ticks the tempo on the wire is measured over (four beats): long
/// enough that the millisecond a USB port is late or early with a tick does
/// not show.
const TEMPO_TICKS: u64 = 96;
/// The fewest ticks a tempo is worked out from, when the clock has just begun.
const TEMPO_MIN_TICKS: u64 = 6;
/// Tick times kept: more than `TEMPO_TICKS`, so that a reader finds both ends
/// of its span untouched by the ticks arriving while it reads.
const TICK_RING: usize = 128;
/// No tick for this long and there is no clock (20 BPM has a tick every
/// 125 ms); the tick that ends such a pause begins the tempo measurement anew.
const CLOCK_GAP_S: f64 = 0.5;
/// Messages kept, and how many of them a snapshot hands out.
const LOG_RING: usize = 16;
pub const LOG_SHOWN: usize = 8;

/// What went over one MIDI port lately, for the screen: the clock's ticks
/// and tempo, the last transport message, when each channel last carried
/// something, the notes sounding and the latest messages. Written by
/// whoever owns the port, one message at a time (`MidiOut` does it under
/// its lock), read by anyone at any time. Atomics only: the writer never
/// waits and never allocates.
pub struct Monitor {
    /// Clock ticks so far.
    ticks: AtomicU64,
    /// Times of the last `TICK_RING` ticks (f64 bits), tick `n` at `n % TICK_RING`.
    tick_t: [AtomicU64; TICK_RING],
    /// The tick the clock began with after its last pause.
    run_from: AtomicU64,
    /// The last of Start, Continue and Stop (0 = none yet).
    transport: AtomicU8,
    /// Messages logged so far: everything but clock ticks and active sensing.
    msgs: AtomicU64,
    /// The last `LOG_RING` of them, message `n` at `n % LOG_RING`: the time
    /// in ms above the status byte and two data bytes.
    log: [AtomicU64; LOG_RING],
    /// Per channel, the time of its last message (f64 bits).
    chan_t: [AtomicU64; 16],
    /// Per channel, one bit per note that is on.
    held: [[AtomicU64; 2]; 16],
}

/// One message of a `Monitor`'s log.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Logged {
    /// When it went over the port (monotonic seconds, to the millisecond).
    pub t: f64,
    /// The status byte and up to two data bytes. A System Exclusive message
    /// has its length in the second byte instead.
    pub bytes: [u8; 3],
}

/// A `Monitor` at one moment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Activity {
    /// Clock ticks so far.
    pub ticks: u64,
    /// Ticks are going by.
    pub clock: bool,
    /// The clock's tempo as it is on the wire, 24 ticks to the beat; `None`
    /// without a clock and for its first few ticks.
    pub clock_bpm: Option<f64>,
    /// The last of `START`, `CONTINUE` and `STOP`, if there was one.
    pub transport: Option<u8>,
    /// Messages so far other than clock ticks and active sensing.
    pub msgs: u64,
    /// The latest of them, newest first.
    pub log: [Option<Logged>; LOG_SHOWN],
    /// Per channel, when it last carried a message (`NEG_INFINITY` = never).
    pub last: [f64; 16],
    /// Per channel, the notes that are on: bit `n` is note `n`.
    pub held: [u128; 16],
}

impl Default for Activity {
    fn default() -> Self {
        Self { ticks: 0, clock: false, clock_bpm: None, transport: None, msgs: 0, log: [None; LOG_SHOWN], last: [f64::NEG_INFINITY; 16], held: [0; 16] }
    }
}

impl Default for Monitor {
    fn default() -> Self {
        Self::new()
    }
}

impl Monitor {
    pub fn new() -> Self {
        Self {
            ticks: AtomicU64::new(0),
            tick_t: std::array::from_fn(|_| AtomicU64::new(0)),
            run_from: AtomicU64::new(0),
            transport: AtomicU8::new(0),
            msgs: AtomicU64::new(0),
            log: std::array::from_fn(|_| AtomicU64::new(0)),
            chan_t: std::array::from_fn(|_| AtomicU64::new(f64::NEG_INFINITY.to_bits())),
            held: std::array::from_fn(|_| [AtomicU64::new(0), AtomicU64::new(0)]),
        }
    }

    /// Take note of one complete message that went over the port at `t`.
    /// Never call this from two threads at once.
    #[inline]
    pub fn record(&self, msg: &[u8], t: f64) {
        use Ordering::{Relaxed, Release};
        let Some(&status) = msg.first() else { return };
        let data = |i: usize| msg.get(i).copied().unwrap_or(0) & 0x7F;
        match status {
            CLOCK => {
                let n = self.ticks.load(Relaxed);
                let after_a_pause = match n.checked_sub(1) {
                    Some(p) => t - f64::from_bits(self.tick_t[p as usize % TICK_RING].load(Relaxed)) > CLOCK_GAP_S,
                    None => true,
                };
                if after_a_pause {
                    self.run_from.store(n, Relaxed);
                }
                self.tick_t[n as usize % TICK_RING].store(t.to_bits(), Relaxed);
                self.ticks.store(n + 1, Release);
                return;
            }
            // Active sensing says nothing but "still here", three times a second.
            0xFE => return,
            START | CONTINUE | STOP => self.transport.store(status, Relaxed),
            0x80..=0xEF => {
                let ch = (status & 0x0F) as usize;
                self.chan_t[ch].store(t.to_bits(), Relaxed);
                let (word, bit) = (&self.held[ch][(data(1) >> 6) as usize], 1u64 << (data(1) & 63));
                match status & 0xF0 {
                    0x90 if data(2) > 0 => {
                        word.fetch_or(bit, Relaxed);
                    }
                    0x80 | 0x90 => {
                        word.fetch_and(!bit, Relaxed);
                    }
                    // all sound off, all notes off and the mode changes that imply it
                    0xB0 if data(1) == 120 || data(1) >= 123 => {
                        for w in &self.held[ch] {
                            w.store(0, Relaxed);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        let (d1, d2) = if status == 0xF0 { (msg.len().min(255) as u8, 0) } else { (data(1), data(2)) };
        let ms = (t.max(0.0) * 1000.0).round() as u64 & (u64::MAX >> 24);
        let n = self.msgs.load(Relaxed);
        self.log[n as usize % LOG_RING].store(ms << 24 | (status as u64) << 16 | (d1 as u64) << 8 | d2 as u64, Relaxed);
        self.msgs.store(n + 1, Release);
    }

    /// What the port carried up to `now`.
    pub fn activity(&self, now: f64) -> Activity {
        use Ordering::{Acquire, Relaxed};
        let mut a = Activity { ticks: self.ticks.load(Acquire), msgs: self.msgs.load(Acquire), ..Activity::default() };
        let tick_at = |n: u64| f64::from_bits(self.tick_t[n as usize % TICK_RING].load(Relaxed));
        if let Some(last) = a.ticks.checked_sub(1) {
            let t_last = tick_at(last);
            a.clock = now - t_last < CLOCK_GAP_S;
            // The tempo of the ticks since the clock began, the last `TEMPO_TICKS` at most.
            let first = self.run_from.load(Relaxed).max(last.saturating_sub(TEMPO_TICKS));
            let n = last.saturating_sub(first);
            let span = t_last - tick_at(first);
            if a.clock && n >= TEMPO_MIN_TICKS && span > 0.0 {
                a.clock_bpm = Some(n as f64 * 60.0 / 24.0 / span);
            }
        }
        a.transport = Some(self.transport.load(Relaxed)).filter(|&b| b != 0);
        let shown = a.msgs.min(LOG_SHOWN as u64);
        for (k, slot) in (0..shown).zip(a.log.iter_mut()) {
            let v = self.log[(a.msgs - 1 - k) as usize % LOG_RING].load(Relaxed);
            *slot = Some(Logged { t: (v >> 24) as f64 / 1000.0, bytes: [(v >> 16) as u8, (v >> 8) as u8, v as u8] });
        }
        for (ch, (last, held)) in a.last.iter_mut().zip(a.held.iter_mut()).enumerate() {
            *last = f64::from_bits(self.chan_t[ch].load(Relaxed));
            *held = (self.held[ch][1].load(Relaxed) as u128) << 64 | self.held[ch][0].load(Relaxed) as u128;
        }
        a
    }
}

/// Human-readable list of rawmidi ports on all cards in `dir`.
fn list_ports(dir: Direction) -> Vec<String> {
    let mut out = Vec::new();
    for card in alsa::card::Iter::new().flatten() {
        let idx = card.get_index();
        let ctl = match alsa::Ctl::from_card(&card, false) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let card_name = card.get_name().unwrap_or_default();
        for info in alsa::rawmidi::Iter::new(&ctl).flatten() {
            if info.get_stream() != dir {
                continue;
            }
            out.push(format!(
                "hw:{},{},{}  {} / {}",
                idx,
                info.get_device(),
                info.get_subdevice(),
                card_name,
                info.get_id().unwrap_or_default()
            ));
        }
    }
    out
}

/// Human-readable list of rawmidi output ports on all cards.
pub fn list_outputs() -> Vec<String> {
    list_ports(Direction::Playback)
}

/// Human-readable list of rawmidi input ports on all cards.
pub fn list_inputs() -> Vec<String> {
    list_ports(Direction::Capture)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut p = Parser::default();
        bytes.iter().filter_map(|&b| p.push(b).map(<[u8]>::to_vec)).collect()
    }

    #[test]
    fn running_status_is_written_out() {
        assert_eq!(parse(&[0x93, 60, 100, 62, 90, 60, 0]), [[0x93, 60, 100], [0x93, 62, 90], [0x93, 60, 0]]);
        // program change and channel pressure have one data byte
        assert_eq!(parse(&[0xC1, 5, 6, 0xD0, 7]), [[0xC1, 5], [0xC1, 6], [0xD0, 7]]);
        // data before any status is nobody's
        assert!(parse(&[60, 100, 0x80]).is_empty());
    }

    #[test]
    fn realtime_bytes_inside_a_message_do_not_break_it() {
        assert_eq!(parse(&[0x90, CLOCK, 60, START, 100, 0xFE, 0xB0, 7, CLOCK, 127]), [[0x90, 60, 100], [0xB0, 7, 127]]);
    }

    #[test]
    fn system_common_messages() {
        // song position, song select, tune request; no running status after them
        assert_eq!(parse(&[0xF2, 1, 2, 3, 4, 0xF3, 9, 0xF6, 0x90, 1, 2]), [vec![0xF2, 1, 2], vec![0xF3, 9], vec![0xF6], vec![0x90, 1, 2]]);
    }

    #[test]
    fn short_sysex_passes_and_long_sysex_is_dropped() {
        assert_eq!(parse(&[0xF0, 0x7F, 0x7F, 6, 2, 0xF7]), [[0xF0, 0x7F, 0x7F, 6, 2, 0xF7]]);
        let mut full = vec![0xF0];
        full.extend(std::iter::repeat(1).take(SYSEX_MAX - 2));
        full.push(0xF7);
        assert_eq!(parse(&full), [full.clone()]);
        let mut long = vec![0xF0];
        long.extend(std::iter::repeat(1).take(SYSEX_MAX - 1));
        long.extend([0xF7, 0x90, 60, 100]);
        assert_eq!(parse(&long), [[0x90, 60, 100]]);
        // a SysEx cut off by another message is dropped, the message is not
        assert_eq!(parse(&[0xF0, 1, 2, 0x90, 60, 100, 0xF7]), [[0x90, 60, 100]]);
    }

    #[test]
    fn the_monitor_measures_the_clock_on_the_wire() {
        let m = Monitor::new();
        assert_eq!(m.activity(1.0), Activity::default());
        // 120 BPM: a tick every 1/48 s
        let dt = 0.5 / 24.0;
        for k in 0..5 {
            m.record(&[CLOCK], 10.0 + k as f64 * dt);
        }
        let a = m.activity(10.0 + 5.0 * dt);
        assert!(a.clock && a.clock_bpm.is_none() && a.ticks == 5, "too few ticks for a tempo: {a:?}");
        for k in 5..400 {
            m.record(&[CLOCK], 10.0 + k as f64 * dt);
        }
        let t = 10.0 + 400.0 * dt;
        let a = m.activity(t);
        assert_eq!(a.ticks, 400);
        assert!((a.clock_bpm.unwrap() - 120.0).abs() < 1e-6, "{a:?}");
        assert!(a.log.iter().all(Option::is_none) && a.msgs == 0, "ticks are not logged");
        // the clock stops: no clock, no tempo
        let a = m.activity(t + 1.0);
        assert!(!a.clock && a.clock_bpm.is_none());
        // and comes back at 90 BPM: the pause is not part of the tempo
        let dt = 60.0 / 90.0 / 24.0;
        for k in 0..12 {
            m.record(&[CLOCK], t + 5.0 + k as f64 * dt);
        }
        let a = m.activity(t + 5.0 + 12.0 * dt);
        assert!((a.clock_bpm.unwrap() - 90.0).abs() < 1e-6, "{a:?}");
        // every tick sent twice, half a millisecond apart, is twice the tempo on the wire
        let m = Monitor::new();
        for k in 0..200 {
            m.record(&[CLOCK], 1.0 + k as f64 * dt);
            m.record(&[CLOCK], 1.0005 + k as f64 * dt);
        }
        let a = m.activity(1.0 + 200.0 * dt);
        assert!((a.clock_bpm.unwrap() - 180.0).abs() < 0.5, "{a:?}");
    }

    #[test]
    fn the_monitor_knows_the_notes_that_sound_and_the_latest_messages() {
        let m = Monitor::new();
        m.record(&[START], 1.0);
        m.record(&[0x99, 36, 100], 1.25);
        m.record(&[0x90, 100, 64], 1.5);
        m.record(&[0xFE], 1.6);
        m.record(&[0xB3, 7, 127], 1.75);
        let a = m.activity(2.0);
        assert_eq!((a.msgs, a.ticks, a.transport), (4, 0, Some(START)));
        assert_eq!(a.held[9], 1 << 36);
        assert_eq!(a.held[0], 1 << 100);
        assert_eq!((a.last[9], a.last[0], a.last[3], a.last[1]), (1.25, 1.5, 1.75, f64::NEG_INFINITY));
        // newest first, the time to the millisecond
        let log: Vec<_> = a.log.iter().flatten().map(|l| (l.t, l.bytes)).collect();
        assert_eq!(log, [(1.75, [0xB3, 7, 127]), (1.5, [0x90, 100, 64]), (1.25, [0x99, 36, 100]), (1.0, [START, 0, 0])]);
        // a note ends with Note Off or with a Note On of velocity 0
        m.record(&[0x89, 36, 0], 2.0);
        m.record(&[0x90, 100, 0], 2.0);
        let a = m.activity(2.0);
        assert_eq!((a.held[9], a.held[0]), (0, 0));
        // ... or with All Notes Off
        m.record(&[0x92, 60, 1], 2.0);
        m.record(&[0x92, 127, 1], 2.0);
        assert_eq!(m.activity(2.0).held[2], 1 << 60 | 1 << 127);
        m.record(&[0xB2, 123, 0], 2.0);
        assert_eq!(m.activity(2.0).held[2], 0);
        // a SysEx is logged with its length, a short message with what it has
        m.record(&[0xF0, 0x7F, 0x7F, 6, 2, 0xF7], 3.0);
        m.record(&[0xC5, 12], 3.0);
        m.record(&[STOP], 3.0);
        let a = m.activity(3.0);
        assert_eq!(a.transport, Some(STOP));
        assert_eq!(a.log[0].unwrap().bytes, [STOP, 0, 0]);
        assert_eq!(a.log[1].unwrap().bytes, [0xC5, 12, 0]);
        assert_eq!(a.log[2].unwrap().bytes, [0xF0, 6, 0]);
        // only the latest are handed out, however many there were
        for k in 0..100u8 {
            m.record(&[0xB0, 1, k], 4.0);
        }
        let a = m.activity(4.0);
        assert_eq!(a.msgs, 112);
        let vals: Vec<u8> = a.log.iter().flatten().map(|l| l.bytes[2]).collect();
        assert_eq!(vals, (100 - LOG_SHOWN as u8..100).rev().collect::<Vec<_>>());
    }
}
