//! Recording takes: MIDI in notes sent back by the engine → the project, frame by frame.
//!
//! A take lasts while playback runs with Rec on; it is a single undo step (the app holds the
//! commit while it lasts). In Pattern mode the engine does not loop: the pattern grows with
//! the playhead and is trimmed to the last recorded note when the take ends.

use seq_edit::{PatternTake, Recorder};
use seq_engine::Shared;
use seq_model::*;

/// What the UI says about recording, this frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Setup {
    pub recording: bool,
    pub song_mode: bool,
    /// Edited pattern (recorded into in Pattern mode).
    pub pattern: PatternId,
    /// Quantization in ticks (0 = off).
    pub grid: Tick,
}

/// Transport as published by the engine.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Transport {
    pub playing: bool,
    /// The engine records (Rec on while playing), as of its last callback.
    pub recording: bool,
    pub playhead: f64,
    /// Pattern the playhead is in (Pattern mode).
    pub pattern: Option<PatternId>,
    /// Beats left in the count-in (0 = none).
    pub count_in: u32,
}

impl Transport {
    pub fn read(shared: &Shared) -> Self {
        let (playing, recording) = shared.transport();
        Transport { playing, recording, playhead: shared.playhead(), pattern: shared.pattern(), count_in: shared.count_in() }
    }

    /// Playing or counting in (the count-in shows as playing).
    pub fn running(&self) -> bool {
        self.playing || self.count_in > 0
    }
}

/// Take in progress.
#[derive(Debug)]
struct Take {
    /// Pattern mode: the pattern recorded into (`None` in Song mode).
    pattern: Option<PatternTake>,
    /// Song mode: a note fell outside every clip (said once per take).
    dropped: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Recording {
    recorder: Recorder,
    take: Option<Take>,
}

impl Recording {
    /// Forgets the held notes (their note-offs will not be recorded).
    pub fn clear_held(&mut self) {
        self.recorder.clear();
    }

    /// Another project: the take and the held notes were on the previous one.
    pub fn reset(&mut self) {
        self.recorder.clear();
        self.take = None;
    }

    /// A take is in progress: the app does not commit an undo step. It lasts until the
    /// engine has stopped recording too (Rec turned off): the keys still held then are
    /// released by the engine, and those notes belong to the take.
    pub fn active(setup: &Setup, transport: &Transport) -> bool {
        transport.running() && setup.recording || transport.recording
    }

    /// Note-on/off recorded by the engine: into the current pattern (Pattern mode), or into
    /// the clip under the playhead (Song mode, `tick` = song position). Returns `true` the
    /// first time in a take that a note is dropped (no clip under the playhead).
    #[allow(clippy::too_many_arguments)]
    pub fn on_recorded(&mut self, project: &mut Project, setup: &Setup, channel: ChannelId, key: u8, vel: u8, tick: f64, time: f64, on: bool) -> bool {
        // Sent while the engine recorded, or when it stopped (the keys still held, released
        // there), possibly after Rec was turned off: recorded all the same.
        let Some(rec) = self.recorder.event(channel, key, vel, tick, time, on) else { return false };
        self.sync_take(project, setup, true);
        let Some(take) = self.take.as_mut() else { return false };
        if let Some(pt) = take.pattern.as_mut() {
            pt.add_note(project, rec.channel, rec.to_note(setup.grid));
        } else if !seq_edit::add_song_recorded_note(project, setup.pattern, &rec, setup.grid) && !take.dropped {
            take.dropped = true;
            return true;
        }
        false
    }

    /// Once per frame, before the undo commit: starts or ends the take, and grows the pattern
    /// with the playhead while recording past its end.
    pub fn frame(&mut self, project: &mut Project, setup: &Setup, transport: &Transport) {
        self.sync_take(project, setup, Self::active(setup, transport));
        if let Some(pt) = self.take.as_ref().and_then(|t| t.pattern)
            && transport.playing
            && transport.pattern == Some(pt.pattern)
        {
            pt.grow_to_position(project, transport.playhead);
        }
    }

    /// Starts or ends the take (`active`: see [`Self::active`]). A switch of pattern or mode
    /// ends it and starts another one. At the end of a Pattern mode take, the bars added past
    /// the last recorded note go.
    fn sync_take(&mut self, project: &mut Project, setup: &Setup, active: bool) {
        let want = (!setup.song_mode).then_some(setup.pattern);
        if self.take.as_ref().is_some_and(|t| !active || t.pattern.map(|p| p.pattern) != want)
            && let Some(pt) = self.take.take().and_then(|t| t.pattern)
        {
            pt.finish(project);
        }
        if active && self.take.is_none() {
            self.take = Some(Take { pattern: want.map(|p| PatternTake::start(project, p)), dropped: false });
        }
    }
}

#[cfg(test)]
mod tests {
    //! The app's recording flow, frame by frame, against the real engine (rendered offline):
    //! the engine's events → `Recording` → the project → the engine graph, with the undo
    //! commit held during the take, in the order `App::update` runs them.

    use super::*;
    use rtrb::{Producer, RingBuffer};
    use seq_edit::History;
    use seq_engine::synth::Synth;
    use seq_engine::{Compiler, Engine, EngineCmd, EngineEvent, EngineHandle, MidiInMsg, PlayMode, SlotKind};

    const SR: u32 = 48_000;
    /// Audio callback between two app frames (~60 fps).
    const CALLBACK: usize = 800;
    /// 120 BPM at 48 kHz: frames per tick.
    const FPT: f64 = 48_000.0 * 60.0 / 120.0 / PPQ as f64;

    struct Sim {
        project: Project,
        history: History,
        rec: Recording,
        engine: Engine,
        handle: EngineHandle,
        midi: Producer<MidiInMsg>,
        compiler: Compiler,
        sent: Option<Project>,
        setup: Setup,
        sent_recording: Option<bool>,
        bar: Tick,
        channel: ChannelId,
        pattern: PatternId,
    }

    impl Sim {
        /// Pattern mode on a 4-bar pattern, Rec and count-in on, stopped.
        fn new() -> Self {
            let mut project = Project::empty();
            let channel = project.add_channel("synth", ChannelKind::Synth(SynthParams::default())).unwrap();
            let pattern = project.patterns[0].id;
            let bar = project.bar_len();
            project.pattern_mut(pattern).unwrap().length = 4 * bar;
            let (tx, rx) = RingBuffer::new(64);
            let (mut engine, handle) = Engine::new(SR, Some(rx), None);
            engine.handle_cmd(EngineCmd::SetSlot(channel, SlotKind::Audio(Box::new(Synth::new(SynthParams::default(), SR)))));
            engine.handle_cmd(EngineCmd::SetLiveChannel(Some(channel)));
            engine.handle_cmd(EngineCmd::SetMode(PlayMode::Pattern(pattern)));
            engine.handle_cmd(EngineCmd::SetCountIn(true));
            let setup = Setup { recording: true, song_mode: false, pattern, grid: 0 };
            let history = History::new(&project, 100);
            let mut sim = Sim {
                project,
                history,
                rec: Recording::default(),
                engine,
                handle,
                midi: tx,
                compiler: Compiler::default(),
                sent: None,
                setup,
                sent_recording: None,
                bar,
                channel,
                pattern,
            };
            sim.frame();
            sim
        }

        fn length(&self) -> Tick {
            self.project.pattern(self.pattern).unwrap().length
        }

        fn notes(&self) -> Vec<Note> {
            self.project.pattern(self.pattern).unwrap().notes.get(&self.channel).cloned().unwrap_or_default()
        }

        fn send(&mut self, cmd: EngineCmd) {
            assert!(self.handle.send(cmd));
        }

        /// One audio callback, then one app frame (`App::update`'s order).
        fn step(&mut self) {
            let mut out = vec![0.0f32; CALLBACK * 2];
            self.engine.process(&mut out, 2, 0.0);
            self.frame();
        }

        fn frame(&mut self) {
            let transport = Transport::read(&self.handle.shared);
            // poll_engine
            let mut recorded = Vec::new();
            while let Some(ev) = self.handle.poll_event() {
                if let EngineEvent::Recorded { channel, key, vel, tick, time, on } = ev {
                    recorded.push((channel, key, vel, tick, time, on));
                }
            }
            self.handle.collect_garbage();
            for (channel, key, vel, tick, time, on) in recorded {
                self.rec.on_recorded(&mut self.project, &self.setup, channel, key, vel, tick, time, on);
            }
            // update
            self.rec.frame(&mut self.project, &self.setup, &transport);
            self.history.commit_if_changed(&self.project, Recording::active(&self.setup, &transport));
            // sync_engine
            if self.sent.as_ref() != Some(&self.project) {
                let g = Box::new(self.compiler.compile(&self.project));
                self.send(EngineCmd::SwapGraph(g));
                self.sent = Some(self.project.clone());
            }
            if self.sent_recording != Some(self.setup.recording) {
                let r = self.setup.recording;
                self.send(EngineCmd::SetRecording(r));
                self.sent_recording = Some(r);
            }
        }

        fn playhead(&self) -> f64 {
            self.handle.shared.playhead()
        }

        /// Runs until the playhead reaches `tick` (playing, past the count-in).
        fn play_to(&mut self, tick: f64) {
            for _ in 0..10_000 {
                if self.handle.shared.playing() && self.playhead() >= tick {
                    return;
                }
                self.step();
            }
            panic!("playhead stuck at {}", self.playhead());
        }

        /// A note played on the MIDI keyboard at `at` ticks, held `held` ticks.
        fn play_note(&mut self, at: f64, held: f64) {
            self.play_to(at);
            self.midi.push(MidiInMsg { bytes: [0x90, 60, 100], len: 3, time: None }).unwrap();
            self.play_to(at + held);
            self.midi.push(MidiInMsg { bytes: [0x80, 60, 0], len: 3, time: None }).unwrap();
            self.step();
        }

        /// Holds key 62 from `at` on.
        fn hold(&mut self, at: f64) {
            self.play_to(at);
            self.midi.push(MidiInMsg { bytes: [0x90, 62, 100], len: 3, time: None }).unwrap();
            self.step();
        }

        fn release(&mut self) {
            self.midi.push(MidiInMsg { bytes: [0x80, 62, 0], len: 3, time: None }).unwrap();
            self.step();
        }

        /// Stop button: `UiAction::Stop`, then frames until the engine has stopped.
        fn stop(&mut self) {
            self.send(EngineCmd::Stop);
            for _ in 0..10 {
                self.step();
            }
            assert!(!self.handle.shared.playing());
        }

        fn play(&mut self) {
            self.send(EngineCmd::Play);
            self.step();
        }

        fn ticks(&self, bars: f64) -> f64 {
            bars * self.bar as f64
        }
    }

    #[test]
    fn take_past_the_end_ends_at_the_bar_of_the_last_note() {
        let mut s = Sim::new();
        s.play();
        assert!(s.handle.shared.count_in() > 0);
        // A note in bar 6 of the 4-bar pattern, then on to bar 9.
        let bar6 = s.ticks(5.0) + 480.0;
        s.play_note(bar6, 480.0);
        s.play_to(s.ticks(8.5));
        assert_eq!(s.length(), 9 * s.bar, "grows live");
        s.stop();
        assert_eq!(s.length(), 6 * s.bar);
        assert_eq!(s.notes().len(), 1);
        assert!(s.notes()[0].start >= 5 * s.bar && s.notes()[0].start < 6 * s.bar, "{:?}", s.notes());
        // A few idle frames later: still 6 bars.
        for _ in 0..30 {
            s.step();
        }
        assert_eq!(s.length(), 6 * s.bar);
        // One undo restores everything.
        assert!(s.history.undo(&mut s.project));
        assert_eq!(s.length(), 4 * s.bar);
        assert!(s.notes().is_empty());
    }

    #[test]
    fn take_without_notes_past_the_end_keeps_the_original_length() {
        // Notes inside the pattern only.
        let mut s = Sim::new();
        s.play();
        s.play_note(s.ticks(1.0) + 480.0, 480.0);
        s.play_to(s.ticks(8.5));
        assert_eq!(s.length(), 9 * s.bar);
        s.stop();
        assert_eq!(s.length(), 4 * s.bar);
        assert_eq!(s.notes().len(), 1);
        assert!(s.history.undo(&mut s.project));
        assert!(s.notes().is_empty());
        assert!(!s.history.can_undo());
        // Nothing recorded at all: no undo step.
        let mut s = Sim::new();
        s.play();
        s.play_to(s.ticks(6.5));
        s.stop();
        assert_eq!(s.length(), 4 * s.bar);
        assert!(!s.history.can_undo());
    }

    #[test]
    fn key_held_at_stop_ends_where_the_take_stops() {
        // The bug of #24 / #33: a note still held when Stop was pressed was dropped, so
        // the pattern ended at the bar of the note before it.
        let mut s = Sim::new();
        s.play();
        s.play_note(s.ticks(4.0) + 480.0, 480.0);
        s.hold(s.ticks(5.5));
        s.play_to(s.ticks(6.25));
        s.stop();
        s.release();
        assert_eq!(s.length(), 7 * s.bar);
        let notes = s.notes();
        assert_eq!(notes.len(), 2, "{notes:?}");
        let held = notes.iter().find(|n| n.key == 62).unwrap();
        let end = (held.start + held.len) as f64;
        assert!((end - s.ticks(6.25)).abs() < 2.0 * CALLBACK as f64 / FPT, "{held:?}");
        // The key released later records nothing more, and one undo restores everything.
        for _ in 0..10 {
            s.step();
        }
        assert_eq!(s.notes().len(), 2);
        assert!(s.history.undo(&mut s.project));
        assert_eq!(s.length(), 4 * s.bar);
        assert!(s.notes().is_empty());
    }

    #[test]
    fn pause_and_rec_off_end_the_take_like_stop() {
        for rec_off in [false, true] {
            let mut s = Sim::new();
            s.play();
            s.play_note(s.ticks(4.0) + 480.0, 480.0);
            s.hold(s.ticks(5.25));
            s.play_to(s.ticks(5.75));
            if rec_off {
                s.setup.recording = false;
            } else {
                s.send(EngineCmd::Pause);
            }
            for _ in 0..10 {
                s.step();
            }
            s.release();
            // Playing on with Rec off: the pattern loops, it does not grow again.
            for _ in 0..200 {
                s.step();
            }
            assert_eq!(s.length(), 6 * s.bar, "rec off: {rec_off}");
            assert_eq!(s.notes().len(), 2, "rec off: {rec_off}");
            assert!(s.history.undo(&mut s.project));
            assert_eq!((s.length(), s.notes().len()), (4 * s.bar, 0), "rec off: {rec_off}");
        }
    }

    #[test]
    fn song_mode_take_records_into_the_clip_without_growing() {
        let mut s = Sim::new();
        let pat = s.pattern;
        s.project.arrangement.clips = vec![Clip { pattern: pat, track: 0, start: 0, len: 4 * s.bar }];
        s.setup.song_mode = true;
        s.send(EngineCmd::SetMode(PlayMode::Song));
        s.frame();
        s.history = History::new(&s.project, 100);
        s.play();
        s.play_note(s.ticks(1.0) + 480.0, 480.0);
        // Held across Stop: kept, ending there.
        s.hold(s.ticks(2.0));
        s.play_to(s.ticks(2.5));
        s.stop();
        s.release();
        assert_eq!(s.length(), 4 * s.bar);
        let notes = s.notes();
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes.iter().all(|n| n.start + n.len <= 4 * s.bar));
        assert!(s.history.undo(&mut s.project));
        assert!(s.notes().is_empty());
    }

    #[test]
    fn timeline_clips_follow_the_take() {
        let mut s = Sim::new();
        let (pat, bar) = (s.pattern, s.bar);
        s.project.arrangement.clips = vec![Clip { pattern: pat, track: 0, start: 0, len: 4 * bar }, Clip { pattern: pat, track: 1, start: 0, len: 2 * bar }];
        s.frame();
        s.history = History::new(&s.project, 100);
        s.play();
        s.play_note(s.ticks(5.0) + 480.0, 480.0);
        s.play_to(s.ticks(7.5));
        s.stop();
        let lens = |s: &Sim| s.project.arrangement.clips.iter().map(|c| c.len).collect::<Vec<_>>();
        assert_eq!(lens(&s), vec![6 * bar, 2 * bar]);
        // The engine got the new arrangement.
        assert_eq!(s.sent.as_ref(), Some(&s.project));
        assert!(s.history.undo(&mut s.project));
        assert_eq!((s.length(), lens(&s)), (4 * bar, vec![4 * bar, 2 * bar]));
    }
}
