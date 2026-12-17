use super::{
    Provider,
    events::{CommandEvent, OpKey},
    provider::{Delta, InterruptedStream, Reply, RequestPlan, request},
    questions::Questions,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

/// Maximum number of runtime envelopes processed before yielding back to terminal input.
pub(in crate::native) const EVENT_BATCH_LIMIT: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::native) enum Phase {
    #[default]
    Idle,
    Requesting,
    ToolRunning,
    AwaitingDecision,
    Conflict,
    Done,
    Cancelled,
}

impl Phase {
    pub(in crate::native) fn is_live(self) -> bool {
        matches!(
            self,
            Self::Requesting | Self::ToolRunning | Self::AwaitingDecision | Self::Conflict
        )
    }

    pub(in crate::native) fn is_busy(self) -> bool {
        matches!(self, Self::Requesting | Self::ToolRunning)
    }

    #[allow(dead_code)]
    pub(in crate::native) fn needs_decision(self) -> bool {
        matches!(self, Self::AwaitingDecision)
    }

    #[allow(dead_code)]
    pub(in crate::native) fn is_conflict(self) -> bool {
        matches!(self, Self::Conflict)
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(in crate::native) enum DecisionKind {
    Approval { title: String, body: String },
    Questions(Questions),
    Conflict { path: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(in crate::native) enum DecisionAnswer {
    Approved,
    Declined,
    Answers(Vec<String>),
    ConflictCompare,
    ConflictRefresh,
    ConflictCancel,
}

#[derive(Debug)]
#[allow(dead_code)]
pub(in crate::native) enum Payload {
    Delta(Delta),
    Command(CommandEvent),
    ToolPhase(String),
    NeedDecision(DecisionKind),
    Decision(DecisionAnswer),
    RequestDone(Reply),
    RequestInterrupted,
    RequestError {
        message: String,
        retryable: bool,
        rate_limited: bool,
    },
    ToolDone,
    Cancelled,
}

#[derive(Debug)]
pub(in crate::native) struct Envelope {
    pub key: OpKey,
    pub payload: Payload,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::native) struct DrainReport {
    pub processed: usize,
    pub accepted: usize,
    pub ignored: usize,
    pub dirty: bool,
    pub hit_limit: bool,
}

#[derive(Debug)]
#[allow(dead_code)]
pub(in crate::native) struct OpState {
    pub key: OpKey,
    pub phase: Phase,
    pub cancel: Arc<AtomicBool>,
    pub output: String,
    pub reasoning: String,
    pub pending_decision: Option<DecisionKind>,
    pub last_decision: Option<DecisionAnswer>,
    pub decision_taken: bool,
    pub command_events: Vec<CommandEvent>,
    pub finished_reply: Option<Reply>,
    pub error: Option<(String, bool, bool)>,
    pub interrupted: bool,
    pub tool_label: Option<String>,
    pub dirty: bool,
}

impl OpState {
    fn new(key: OpKey) -> Self {
        Self {
            key,
            phase: Phase::Requesting,
            cancel: Arc::new(AtomicBool::new(false)),
            output: String::new(),
            reasoning: String::new(),
            pending_decision: None,
            last_decision: None,
            decision_taken: false,
            command_events: Vec::new(),
            finished_reply: None,
            error: None,
            interrupted: false,
            tool_label: None,
            dirty: false,
        }
    }
}

/// Single-owner UI runtime coordinating scoped asynchronous operations across session tabs.
/// `!Send` resources (`Agent<'a>`, terminal `Screen`, `Profile`, Rhai engines) stay strictly on
/// the UI thread while background workers communicate only through `OpKey`-tagged `Envelope`s.
#[derive(Default)]
pub(in crate::native) struct Runtime {
    sessions: HashMap<u128, OpState>,
    retired: HashSet<OpKey>,
    active_session: Option<u128>,
    notifications: HashMap<u128, String>,
    completed_tools: HashMap<(u128, u64), HashSet<String>>,
}

impl Runtime {
    pub(in crate::native) fn start(&mut self, key: OpKey) {
        if let Some(prev) = self.sessions.get(&key.session)
            && prev.key != key
        {
            prev.cancel.store(true, Ordering::Relaxed);
            self.retired.insert(prev.key);
        }
        self.retired.remove(&key);
        self.sessions.insert(key.session, OpState::new(key));
    }

    pub(in crate::native) fn retire(&mut self, key: OpKey) {
        self.retired.insert(key);
        if let Some(state) = self.sessions.get_mut(&key.session)
            && state.key == key
        {
            state.cancel.store(true, Ordering::Relaxed);
            state.pending_decision = None;
            if state.phase != Phase::Done {
                state.phase = Phase::Cancelled;
            }
            state.dirty = true;
        }
    }

    pub(in crate::native) fn accepts(&self, key: OpKey) -> bool {
        if self.retired.contains(&key) {
            return false;
        }
        self.sessions
            .get(&key.session)
            .is_some_and(|state| state.key == key && state.phase.is_live())
    }

    pub(in crate::native) fn dispatch(&mut self, event: Envelope) -> bool {
        if !self.accepts(event.key) {
            return false;
        }
        let Some(state) = self.sessions.get_mut(&event.key.session) else {
            return false;
        };
        match event.payload {
            Payload::Delta(Delta::Content(text)) => {
                if !text.is_empty() {
                    state.output.push_str(&text);
                    state.dirty = true;
                }
            }
            Payload::Delta(Delta::Reasoning(text)) => {
                if !text.is_empty() {
                    state.reasoning.push_str(&text);
                    state.dirty = true;
                }
            }
            Payload::Command(cmd) => {
                state.phase = Phase::ToolRunning;
                state.command_events.push(cmd);
                state.dirty = true;
            }
            Payload::ToolPhase(label) => {
                state.phase = Phase::ToolRunning;
                state.tool_label = Some(label);
                state.dirty = true;
            }
            Payload::NeedDecision(kind) => {
                state.phase = match &kind {
                    DecisionKind::Conflict { .. } => Phase::Conflict,
                    _ => Phase::AwaitingDecision,
                };
                state.pending_decision = Some(kind);
                state.decision_taken = false;
                state.dirty = true;
            }
            Payload::Decision(answer) => {
                if !matches!(state.phase, Phase::AwaitingDecision | Phase::Conflict)
                    || state.decision_taken
                {
                    return false;
                }
                state.decision_taken = true;
                state.pending_decision = None;
                state.last_decision = Some(answer);
                state.phase = Phase::ToolRunning;
                state.dirty = true;
            }
            Payload::RequestDone(reply) => {
                state.finished_reply = Some(reply);
                state.phase = Phase::Done;
                state.dirty = true;
            }
            Payload::RequestInterrupted => {
                state.interrupted = true;
                state.phase = Phase::Done;
                state.dirty = true;
            }
            Payload::RequestError {
                message,
                retryable,
                rate_limited,
            } => {
                state.error = Some((message, retryable, rate_limited));
                state.phase = Phase::Done;
                state.dirty = true;
            }
            Payload::ToolDone => {
                state.phase = Phase::Done;
                state.dirty = true;
            }
            Payload::Cancelled => {
                state.cancel.store(true, Ordering::Relaxed);
                state.pending_decision = None;
                state.phase = Phase::Cancelled;
                state.dirty = true;
                self.retired.insert(event.key);
            }
        }
        true
    }

    /// Drains at most `limit` envelopes from `rx` so the UI loop stays responsive to input
    /// between bursts. Unread envelopes remain buffered in `rx` so no streamed text is lost.
    pub(in crate::native) fn drain_batch(
        &mut self,
        rx: &mpsc::Receiver<Envelope>,
        limit: usize,
    ) -> DrainReport {
        let cap = limit.max(1);
        let mut report = DrainReport::default();
        for _ in 0..cap {
            match rx.try_recv() {
                Ok(env) => {
                    report.processed += 1;
                    if self.dispatch(env) {
                        report.accepted += 1;
                        report.dirty = true;
                    } else {
                        report.ignored += 1;
                    }
                }
                Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
            }
        }
        report.hit_limit = report.processed == cap;
        report
    }

    pub(in crate::native) fn cancel_token(&self, key: OpKey) -> Option<Arc<AtomicBool>> {
        self.sessions
            .get(&key.session)
            .filter(|state| state.key == key)
            .map(|state| Arc::clone(&state.cancel))
    }

    pub(in crate::native) fn state(&self, session: u128) -> Option<&OpState> {
        self.sessions.get(&session)
    }

    pub(in crate::native) fn state_mut(&mut self, session: u128) -> Option<&mut OpState> {
        self.sessions.get_mut(&session)
    }

    pub(in crate::native) fn phase(&self, session: u128) -> Phase {
        self.sessions
            .get(&session)
            .map_or(Phase::Idle, |state| state.phase)
    }

    pub(in crate::native) fn set_active_session(&mut self, session: u128) {
        self.active_session = Some(session);
    }

    #[allow(dead_code)]
    pub(in crate::native) fn active_session(&self) -> Option<u128> {
        self.active_session
    }

    /// Stores a background notification for a session without changing `active_session`.
    #[allow(dead_code)]
    pub(in crate::native) fn notify(&mut self, session: u128, text: impl Into<String>) {
        self.notifications.insert(session, text.into());
    }

    #[allow(dead_code)]
    pub(in crate::native) fn take_notification(&mut self, session: u128) -> Option<String> {
        self.notifications.remove(&session)
    }

    /// Records a completed tool invocation for `(session, turn)` so `/continue` will not repeat it.
    pub(in crate::native) fn record_completed_tool(
        &mut self,
        session: u128,
        turn: u64,
        signature: String,
    ) {
        self.completed_tools
            .entry((session, turn))
            .or_default()
            .insert(signature);
    }

    pub(in crate::native) fn is_tool_completed(
        &self,
        session: u128,
        turn: u64,
        signature: &str,
    ) -> bool {
        self.completed_tools
            .get(&(session, turn))
            .is_some_and(|set| set.contains(signature))
    }

    pub(in crate::native) fn clear_session(&mut self, session: u128) {
        if let Some(state) = self.sessions.remove(&session) {
            state.cancel.store(true, Ordering::Relaxed);
            self.retired.insert(state.key);
        }
        self.notifications.remove(&session);
        self.completed_tools.retain(|&(s, _), _| s != session);
    }

    /// Spawns a provider HTTP streaming request on a worker thread, publishing scoped `Envelope`s
    /// into `tx` and observing the operation's cancel token.
    pub(in crate::native) fn spawn_provider_request(
        &mut self,
        key: OpKey,
        provider: Provider,
        plan: RequestPlan,
        tx: mpsc::Sender<Envelope>,
    ) -> Arc<AtomicBool> {
        self.start(key);
        let cancel = self
            .cancel_token(key)
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let worker_cancel = Arc::clone(&cancel);
        std::thread::spawn(move || {
            let (delta_tx, delta_rx) = mpsc::channel::<Delta>();
            let forward_tx = tx.clone();
            let forwarder = std::thread::spawn(move || {
                while let Ok(delta) = delta_rx.recv() {
                    if forward_tx
                        .send(Envelope {
                            key,
                            payload: Payload::Delta(delta),
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let result = request(&provider, &plan, &worker_cancel, delta_tx);
            let _ = forwarder.join();
            let payload = if worker_cancel.load(Ordering::Relaxed) {
                Payload::Cancelled
            } else {
                match result {
                    Ok(reply) => Payload::RequestDone(reply),
                    Err(error) if error.is::<InterruptedStream>() => Payload::RequestInterrupted,
                    Err(error) => {
                        let rate_limited = error.is::<super::subagents::ConcurrencyError>()
                            || error.to_string().contains("HTTP 429");
                        Payload::RequestError {
                            message: error.to_string(),
                            retryable: false,
                            rate_limited,
                        }
                    }
                }
            };
            let _ = tx.send(Envelope { key, payload });
        });
        cancel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui12_16_late_event() {
        let mut r = Runtime::default();
        let a = OpKey {
            session: 11,
            turn: 1,
            op: 4,
        };
        r.start(a);
        assert!(!r.accepts(OpKey { session: 12, ..a }));
        r.retire(a);
        r.start(OpKey { turn: 2, ..a });
        assert!(!r.accepts(a));
    }

    #[test]
    fn tui12_16_synthetic_stream_and_bounded_batching_no_text_loss() {
        let mut r = Runtime::default();
        let key = OpKey {
            session: 7,
            turn: 1,
            op: 1,
        };
        r.start(key);
        let (tx, rx) = mpsc::channel();
        let mut expected = String::new();
        for i in 0..200 {
            let chunk = format!("chunk-{i} ");
            expected.push_str(&chunk);
            tx.send(Envelope {
                key,
                payload: Payload::Delta(Delta::Content(chunk)),
            })
            .unwrap();
        }
        tx.send(Envelope {
            key,
            payload: Payload::Delta(Delta::Reasoning("thought".into())),
        })
        .unwrap();
        drop(tx);

        // Drain in bounded batches of 32 — simulates reading input between bursts.
        let mut batches = 0;
        loop {
            let report = r.drain_batch(&rx, 32);
            if report.processed == 0 {
                break;
            }
            batches += 1;
            assert!(report.processed <= 32);
            assert!(report.dirty);
        }
        assert!(batches >= 7, "expected bounded multi-batch drain");
        let st = r.state(7).unwrap();
        assert_eq!(st.output, expected);
        assert_eq!(st.reasoning, "thought");
    }

    #[test]
    fn tui12_16_interleaved_sources_do_not_steal_focus() {
        let mut r = Runtime::default();
        let a = OpKey {
            session: 1,
            turn: 1,
            op: 1,
        };
        let b = OpKey {
            session: 2,
            turn: 1,
            op: 1,
        };
        r.set_active_session(1);
        r.start(a);
        r.start(b);

        let (tx, rx) = mpsc::channel();
        tx.send(Envelope {
            key: a,
            payload: Payload::Delta(Delta::Content("A1 ".into())),
        })
        .unwrap();
        tx.send(Envelope {
            key: b,
            payload: Payload::Delta(Delta::Content("B1 ".into())),
        })
        .unwrap();
        tx.send(Envelope {
            key: OpKey { session: 3, ..a },
            payload: Payload::Delta(Delta::Content("IGNORED".into())),
        })
        .unwrap();
        tx.send(Envelope {
            key: b,
            payload: Payload::Command(CommandEvent::Started("cargo test".into())),
        })
        .unwrap();
        tx.send(Envelope {
            key: a,
            payload: Payload::Delta(Delta::Content("A2".into())),
        })
        .unwrap();
        drop(tx);

        let report = r.drain_batch(&rx, EVENT_BATCH_LIMIT);
        assert_eq!(report.accepted, 4);
        assert_eq!(report.ignored, 1);

        r.notify(2, "Tab B finished a command");
        assert_eq!(
            r.active_session(),
            Some(1),
            "background notification must not steal active focus"
        );
        assert_eq!(r.state(1).unwrap().output, "A1 A2");
        assert_eq!(r.state(2).unwrap().output, "B1 ");
        assert_eq!(r.phase(2), Phase::ToolRunning);
        assert_eq!(
            r.take_notification(2).as_deref(),
            Some("Tab B finished a command")
        );
    }

    #[test]
    fn tui12_16_duplicate_decision_and_decision_after_cancel_rejected() {
        let mut r = Runtime::default();
        let a = OpKey {
            session: 5,
            turn: 1,
            op: 1,
        };
        r.start(a);
        assert!(r.dispatch(Envelope {
            key: a,
            payload: Payload::NeedDecision(DecisionKind::Approval {
                title: "Approve".into(),
                body: "Run test".into(),
            }),
        }));
        assert_eq!(r.phase(5), Phase::AwaitingDecision);
        // First decision accepted (one-shot)
        assert!(r.dispatch(Envelope {
            key: a,
            payload: Payload::Decision(DecisionAnswer::Approved),
        }));
        assert_eq!(r.phase(5), Phase::ToolRunning);
        // Duplicate decision for same op rejected
        assert!(!r.dispatch(Envelope {
            key: a,
            payload: Payload::Decision(DecisionAnswer::Approved),
        }));

        // Cancel during decision -> subsequent approval must be rejected
        let b = OpKey {
            session: 5,
            turn: 2,
            op: 1,
        };
        r.start(b);
        assert!(r.dispatch(Envelope {
            key: b,
            payload: Payload::NeedDecision(DecisionKind::Approval {
                title: "Approve".into(),
                body: "Write file".into(),
            }),
        }));
        assert!(r.dispatch(Envelope {
            key: b,
            payload: Payload::Cancelled,
        }));
        assert_eq!(r.phase(5), Phase::Cancelled);
        assert!(r.cancel_token(b).unwrap().load(Ordering::Relaxed));
        assert!(!r.dispatch(Envelope {
            key: b,
            payload: Payload::Decision(DecisionAnswer::Approved),
        }));
        assert!(!r.accepts(b));
    }

    #[test]
    fn tui12_16_connection_error_and_continue_tool_dedup() {
        let mut r = Runtime::default();
        let key = OpKey {
            session: 9,
            turn: 3,
            op: 1,
        };
        r.start(key);
        assert!(r.dispatch(Envelope {
            key,
            payload: Payload::RequestError {
                message: "Provider connection failed".into(),
                retryable: true,
                rate_limited: false,
            },
        }));
        assert_eq!(r.phase(9), Phase::Done);
        assert!(!r.accepts(key));
        let st = r.state(9).unwrap();
        assert_eq!(
            st.error.as_ref().map(|(m, retry, _)| (m.as_str(), *retry)),
            Some(("Provider connection failed", true))
        );

        // Tool completion ledger prevents repeating finished tools on /continue
        assert!(!r.is_tool_completed(9, 3, "call_1:write"));
        r.record_completed_tool(9, 3, "call_1:write".into());
        assert!(r.is_tool_completed(9, 3, "call_1:write"));
        assert!(!r.is_tool_completed(9, 4, "call_1:write"));
    }
}
