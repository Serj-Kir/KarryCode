#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(in crate::native) struct OpKey {
    pub session: u128,
    pub turn: u64,
    pub op: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::native) enum CommandEvent {
    Started(String),
    Out(String),
    Err(String),
    Done {
        code: Option<i32>,
        ms: u64,
        cancelled: bool,
    },
}

pub(in crate::native) const PROBE_SHOW_MS: u64 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeState {
    Pending,
    Accepted,
    Cancelled,
}

#[derive(Clone, Copy, Debug)]
pub(in crate::native) struct Probe {
    key: OpKey,
    state: ProbeState,
}

impl Probe {
    pub(in crate::native) fn new(key: OpKey) -> Self {
        Self {
            key,
            state: ProbeState::Pending,
        }
    }

    pub(in crate::native) fn key(&self) -> OpKey {
        self.key
    }

    pub(in crate::native) fn visible(&self, ms: u64) -> bool {
        self.state == ProbeState::Pending && ms >= PROBE_SHOW_MS
    }

    pub(in crate::native) fn cancel(&mut self) {
        if self.state == ProbeState::Pending {
            self.state = ProbeState::Cancelled;
        }
    }

    pub(in crate::native) fn is_accepted(&self) -> bool {
        self.state == ProbeState::Accepted
    }

    /// One-shot transition to completed state; requires all fields of `OpKey` to match.
    pub(in crate::native) fn accept(&mut self, key: OpKey) -> bool {
        if self.state == ProbeState::Pending && self.key == key {
            self.state = ProbeState::Accepted;
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(in crate::native) struct KeyGen {
    session: u128,
    turn: u64,
    op: u64,
}

impl KeyGen {
    #[allow(dead_code)]
    pub(in crate::native) fn new() -> Self {
        let mut bytes = [0u8; 16];
        let _ = getrandom::fill(&mut bytes);
        let session = u128::from_le_bytes(bytes).max(1);
        Self {
            session,
            turn: 0,
            op: 0,
        }
    }

    pub(in crate::native) fn for_session(session: u128) -> Self {
        Self {
            session: session.max(1),
            turn: 0,
            op: 0,
        }
    }

    pub(in crate::native) fn turn(&self) -> u64 {
        self.turn
    }

    pub(in crate::native) fn next_turn(&mut self) -> u64 {
        self.turn = self.turn.saturating_add(1);
        self.op = 0;
        self.turn
    }

    pub(in crate::native) fn next_op(&mut self) -> OpKey {
        self.op = self.op.saturating_add(1);
        OpKey {
            session: self.session,
            turn: self.turn,
            op: self.op,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui12_06_late() {
        let k = OpKey {
            session: 1,
            turn: 8,
            op: 2,
        };
        let mut p = Probe::new(k);
        assert!(!p.visible(299));
        assert!(p.visible(301));
        p.cancel();
        assert!(!p.visible(500));
        assert!(!p.accept(k));
    }

    #[test]
    fn tui12_06_one_shot_and_key_fields() {
        let k = OpKey {
            session: 10,
            turn: 2,
            op: 5,
        };
        let mut p = Probe::new(k);
        assert!(!p.accept(OpKey { session: 11, ..k }));
        assert!(!p.accept(OpKey { turn: 3, ..k }));
        assert!(!p.accept(OpKey { op: 6, ..k }));
        assert!(p.visible(300));
        assert!(p.accept(k));
        assert!(p.is_accepted());
        assert!(!p.visible(500));
        // Second accept on same key must fail (one-shot)
        assert!(!p.accept(k));
        // Canceling after accept does not revoke accepted state
        p.cancel();
        assert!(p.is_accepted());
    }
}
