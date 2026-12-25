//! Per-command step timestamps and their statistics.
//!
//! Records hold only `&'static str` names besides times, so spoken text, audio, page
//! content and keys cannot be stored in them.

use std::{
    collections::VecDeque,
    fmt::Write,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

/// Identifies one utterance or typed command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CommandId(u64);

impl CommandId {
    /// A new ID, unique in this process. Any thread may call it.
    pub fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// Steps of a command, in the order they happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    SpeechEnd,
    SilenceConfirmed,
    SttDone,
    Parsed,
    UploadStart,
    FirstByte,
    ResponseDone,
    ActionSent,
    Visible,
}

const STEPS: [Step; 9] = [
    Step::SpeechEnd,
    Step::SilenceConfirmed,
    Step::SttDone,
    Step::Parsed,
    Step::UploadStart,
    Step::FirstByte,
    Step::ResponseDone,
    Step::ActionSent,
    Step::Visible,
];

#[derive(Clone, Copy, Debug)]
pub struct Record {
    pub id: CommandId,
    /// The command type, from `Command::kind`.
    pub kind: &'static str,
    pub engine: &'static str,
    pub result: &'static str,
    marks: [Option<Instant>; STEPS.len()],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stats {
    pub count: usize,
    pub median: Duration,
    pub p95: Duration,
    pub max: Duration,
}

impl Stats {
    /// `None` without samples. p95 uses the nearest rank.
    pub fn of(mut samples: Vec<Duration>) -> Option<Self> {
        samples.sort_unstable();
        let count = samples.len();
        let max = *samples.last()?;
        Some(Self {
            count,
            median: (samples[(count - 1) / 2] + samples[count / 2]) / 2,
            p95: samples[(count * 95).div_ceil(100) - 1],
            max,
        })
    }
}

/// The latest commands, up to a fixed capacity.
pub struct Metrics {
    records: VecDeque<Record>,
    capacity: usize,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new(1000)
    }
}

impl Metrics {
    pub fn new(capacity: usize) -> Self {
        Self {
            records: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    /// Records when a command reached a step.
    pub fn mark(&mut self, id: CommandId, step: Step, at: Instant) {
        self.record(id).marks[step as usize] = Some(at);
    }

    pub fn set_kind(&mut self, id: CommandId, kind: &'static str) {
        self.record(id).kind = kind;
    }

    pub fn set_engine(&mut self, id: CommandId, engine: &'static str) {
        self.record(id).engine = engine;
    }

    pub fn set_result(&mut self, id: CommandId, result: &'static str) {
        self.record(id).result = result;
    }

    pub fn records(&self) -> impl Iterator<Item = &Record> {
        self.records.iter()
    }

    /// Time between two steps, over the commands that have both.
    pub fn between(&self, from: Step, to: Step) -> Option<Stats> {
        let samples = self.records.iter().filter_map(|record| {
            let start = record.marks[from as usize]?;
            Some(record.marks[to as usize]?.saturating_duration_since(start))
        });
        Stats::of(samples.collect())
    }

    /// Time each step took since the previous step the command went through.
    pub fn step(&self, step: Step) -> Option<Stats> {
        let samples = self.records.iter().filter_map(|record| {
            let end = record.marks[step as usize]?;
            let start = record.marks[..step as usize]
                .iter()
                .rev()
                .find_map(|m| *m)?;
            Some(end.saturating_duration_since(start))
        });
        Stats::of(samples.collect())
    }

    /// One line per recorded command with its type, engine, result and step
    /// offsets. It contains no spoken text, audio or page content.
    pub fn log(&self) -> String {
        let mut out = String::new();
        for record in &self.records {
            let mut first: Option<Instant> = None;
            let mut steps = String::new();
            for step in STEPS {
                if let Some(mark) = record.marks[step as usize] {
                    let base = *first.get_or_insert(mark);
                    if !steps.is_empty() {
                        steps.push(',');
                    }
                    let offset = mark.saturating_duration_since(base).as_secs_f64() * 1000.0;
                    let _ = write!(steps, "{step:?}+{offset:.2}ms");
                }
            }
            let _ = writeln!(
                out,
                "command {:?} kind={} engine={} result={} {steps}",
                record.id, record.kind, record.engine, record.result
            );
        }
        out
    }

    /// One line per step with data.
    pub fn report(&self) -> String {
        let mut out = String::new();
        for step in STEPS {
            if let Some(s) = self.step(step) {
                // Writing to a String cannot fail.
                let _ = writeln!(
                    out,
                    "{step:?}: n={} median={:?} p95={:?} max={:?}",
                    s.count, s.median, s.p95, s.max
                );
            }
        }
        out
    }

    fn record(&mut self, id: CommandId) -> &mut Record {
        // Recent commands are the ones being marked, so search from the back.
        let index = match self.records.iter().rposition(|r| r.id == id) {
            Some(index) => index,
            None => {
                if self.records.len() == self.capacity {
                    self.records.pop_front();
                }
                self.records.push_back(Record {
                    id,
                    kind: "unknown",
                    engine: "none",
                    result: "pending",
                    marks: [None; STEPS.len()],
                });
                self.records.len() - 1
            }
        };
        &mut self.records[index]
    }
}
