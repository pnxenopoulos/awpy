//! Verify the decoder inputs used by projected keyframe workers. Entity
//! decoding reads the tick interval and the instance baselines of tracked
//! classes. Other string-table entries can differ without affecting a player
//! row, but their updates must still be applied in order by the verifier.

use pbdems2::ParserState;

#[derive(Default)]
pub(super) struct Trace {
    commands: Vec<usize>,
    reads: Vec<Read>,
}

pub(super) struct Read {
    position: (usize, usize),
    interval: u32,
    baselines: Vec<(i32, Option<Box<[u8]>>)>,
}

impl Read {
    fn matches(&self, state: &ParserState) -> bool {
        self.interval == state.tick_interval().to_bits()
            && self.baselines.iter().all(|(class, bytes)| {
                state.string_tables().instance_baseline(*class) == bytes.as_deref()
            })
    }
}

pub(super) enum Audit {
    Record {
        classes: Vec<i32>,
        dirty: bool,
        trace: Trace,
    },
    Verify {
        reads: Vec<Read>,
        valid: bool,
    },
}

impl Audit {
    pub(super) fn record(classes: Vec<i32>) -> Self {
        Self::Record {
            classes,
            dirty: true,
            trace: Trace::default(),
        }
    }

    pub(super) fn into_trace(self) -> Trace {
        match self {
            Self::Record { trace, .. } => trace,
            Self::Verify { .. } => unreachable!(),
        }
    }

    pub(super) fn verifier(traces: impl IntoIterator<Item = Trace>) -> (Vec<usize>, Self) {
        let mut combined = Trace::default();
        for mut trace in traces {
            combined.commands.append(&mut trace.commands);
            combined.reads.append(&mut trace.reads);
        }
        combined.commands.sort_unstable();
        combined.commands.dedup();
        // Pop in stream order, checking both reads if two workers overlap.
        combined
            .reads
            .sort_unstable_by_key(|r| std::cmp::Reverse(r.position));
        (
            combined.commands,
            Self::Verify {
                reads: combined.reads,
                valid: true,
            },
        )
    }

    pub(super) fn verified(&self) -> bool {
        matches!(self, Self::Verify { reads, valid: true } if reads.is_empty())
    }

    pub(super) fn metadata_changed(&mut self, offset: usize) {
        if let Self::Record { dirty, trace, .. } = self {
            *dirty = true;
            if trace.commands.last() != Some(&offset) {
                trace.commands.push(offset);
            }
        }
    }

    /// Return true when this is the sparse verification pass and the entity
    /// payload can be skipped. Record just the first read after a change.
    pub(super) fn entity_read(&mut self, position: (usize, usize), state: &ParserState) -> bool {
        match self {
            Self::Record {
                classes,
                dirty,
                trace,
            } => {
                if std::mem::take(dirty) {
                    if trace.commands.last() != Some(&position.0) {
                        trace.commands.push(position.0);
                    }
                    trace.reads.push(Read {
                        position,
                        interval: state.tick_interval().to_bits(),
                        baselines: classes
                            .iter()
                            .map(|&id| {
                                (
                                    id,
                                    state.string_tables().instance_baseline(id).map(Box::from),
                                )
                            })
                            .collect(),
                    });
                }
                false
            }
            Self::Verify { reads, valid } => {
                while reads.last().is_some_and(|r| r.position == position) {
                    *valid &= reads.pop().unwrap().matches(state);
                }
                true
            }
        }
    }
}
