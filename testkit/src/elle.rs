//! Elle history recorder (plan-elle.md step E1).
//!
//! Elle (via elle-cli) infers consistency anomalies purely from the
//! *observed* real-time order of invoke/ok/fail events — it never sees our
//! lock-ordering or thread-scheduling. If the recorded order misrepresents
//! real time, Elle's inference is unsound: a history that looks clean to it
//! might hide a real anomaly, or vice versa. So the entire correctness story
//! lives in one place: a single `Mutex<Vec<Event>>`, where an event's
//! `index` is `events.len()` *at push time, under the lock*. Because the
//! vector only ever grows (nothing is removed or reordered), that index is
//! both a correct real-time sequence number and the event's final position
//! in storage — two facts `write_json` re-asserts at read time.
//!
//! The JSON schema (locked against elle-cli 0.1.11 in the E0 spike, see
//! docs/plan-elle.md) is closed: three fixed keyword strings
//! (`"invoke"`/`"ok"`/`"fail"`, `"append"`/`"r"`) plus integers and lists of
//! integers — nothing that needs string escaping. Pulling in `serde_json`
//! for that would add a dependency for zero gain, so the encoder below is
//! hand-rolled.

use std::path::Path;
use std::sync::Mutex;

/// One operation within a transaction: append a value to a key's list, or
/// read a key's whole list. `Read.list` is `None` while only invoked (the
/// outcome isn't known yet) and `Some(observed)` once completed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MicroOp {
    Append { key: u64, val: i64 },
    Read { key: u64, list: Option<Vec<i64>> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventKind {
    Invoke,
    Ok,
    Fail,
}

impl EventKind {
    fn as_str(self) -> &'static str {
        match self {
            EventKind::Invoke => "invoke",
            EventKind::Ok => "ok",
            EventKind::Fail => "fail",
        }
    }
}

struct Event {
    index: usize,
    process: u32,
    kind: EventKind,
    ops: Vec<MicroOp>,
}

/// Opaque handle returned by [`HistoryRecorder::invoke`], carrying the
/// process id and the invoked ops forward to the matching [`HistoryRecorder::ok`]
/// or [`HistoryRecorder::fail`] call.
pub struct InvokeToken {
    process: u32,
    ops: Vec<MicroOp>,
}

/// Thread-safe recorder of an Elle-format transaction history. See the
/// module docs for the ordering invariant that makes it sound to feed to
/// elle-cli.
pub struct HistoryRecorder {
    events: Mutex<Vec<Event>>,
}

impl Default for HistoryRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl HistoryRecorder {
    pub fn new() -> Self {
        HistoryRecorder {
            events: Mutex::new(Vec::new()),
        }
    }

    /// Records a transaction's invocation and returns a token to complete it
    /// with. `ops` is what the caller is *about* to do; any `Read` values
    /// must still be `None` (the outcome isn't observed yet).
    pub fn invoke(&self, process: u32, ops: Vec<MicroOp>) -> InvokeToken {
        assert!(!ops.is_empty(), "invoke() requires at least one micro-op");
        let mut events = self.events.lock().unwrap();
        let index = events.len();
        events.push(Event {
            index,
            process,
            kind: EventKind::Invoke,
            ops: ops.clone(),
        });
        InvokeToken { process, ops }
    }

    /// Records a transaction's successful completion. `completed_ops` must
    /// match the invoked ops positionally: same length, same op variant and
    /// key per position (and same `val` for `Append`); every `Read` must now
    /// carry `Some(observed)`. This pair-assert catches a caller reporting a
    /// different transaction than the one it invoked.
    pub fn ok(&self, token: InvokeToken, completed_ops: Vec<MicroOp>) {
        assert_ops_correspond(&token.ops, &completed_ops);
        let mut events = self.events.lock().unwrap();
        let index = events.len();
        events.push(Event {
            index,
            process: token.process,
            kind: EventKind::Ok,
            ops: completed_ops,
        });
    }

    /// Records a transaction's abort by re-logging its invoked ops verbatim
    /// as a `"fail"` event. Callers must use this ONLY for a definite abort
    /// (e.g. a detected write conflict) — never for an ambiguous outcome
    /// (crash mid-commit, timeout with unknown server-side result), which
    /// Elle models as `:info`, not `:fail`; this recorder has no such event
    /// and asserts that every invocation it carries is non-empty, the same
    /// invariant `invoke` established.
    pub fn fail(&self, token: InvokeToken) {
        assert!(
            !token.ops.is_empty(),
            "fail() token must carry its invoked ops"
        );
        let mut events = self.events.lock().unwrap();
        let index = events.len();
        events.push(Event {
            index,
            process: token.process,
            kind: EventKind::Fail,
            ops: token.ops,
        });
    }

    /// Total events recorded so far (invoke + ok + fail, each counted once).
    pub fn event_count(&self) -> usize {
        self.events.lock().unwrap().len()
    }

    /// Writes the full history as one JSON array in elle-cli's `list-append`
    /// schema.
    pub fn write_json(&self, path: &Path) -> std::io::Result<()> {
        let events = self.events.lock().unwrap();
        let mut json = String::from("[");
        for (position, event) in events.iter().enumerate() {
            // Re-assert at read time what `invoke`/`ok`/`fail` established at
            // push time: index == storage position. A mismatch here would
            // mean the recorded order no longer reflects real time, which is
            // exactly the corruption this whole module exists to prevent.
            assert_eq!(
                position, event.index,
                "event index must match storage position"
            );
            if position > 0 {
                json.push(',');
            }
            json.push_str("{\"index\":");
            json.push_str(&event.index.to_string());
            json.push_str(",\"process\":");
            json.push_str(&event.process.to_string());
            json.push_str(",\"type\":\"");
            json.push_str(event.kind.as_str());
            json.push_str("\",\"value\":");
            json.push_str(&encode_ops(&event.ops));
            json.push('}');
        }
        json.push(']');
        std::fs::write(path, json)
    }
}

/// Pair-assert for [`HistoryRecorder::ok`]: the completed ops must be the
/// same shape as the invoked ones, differing only in `Read` lists going from
/// unobserved to observed.
fn assert_ops_correspond(invoked: &[MicroOp], completed: &[MicroOp]) {
    assert_eq!(
        invoked.len(),
        completed.len(),
        "ok() must report the same number of ops as invoke()"
    );
    for (inv, comp) in invoked.iter().zip(completed.iter()) {
        match (inv, comp) {
            (MicroOp::Append { key: k1, val: v1 }, MicroOp::Append { key: k2, val: v2 }) => {
                assert_eq!((k1, v1), (k2, v2), "ok() append must match invoke() append");
            }
            (MicroOp::Read { key: k1, .. }, MicroOp::Read { key: k2, list }) => {
                assert_eq!(k1, k2, "ok() read key must match invoke() read key");
                assert!(
                    list.is_some(),
                    "ok() read must carry an observed list, not None"
                );
            }
            _ => panic!("ok() op variant must match invoke() op variant at the same position"),
        }
    }
}

/// Hand-rolled encoder for one transaction's micro-ops: `["append", k, v]`
/// / `["r", k, null|[v, ...]]`. See the module docs for why this isn't
/// `serde_json`.
fn encode_ops(ops: &[MicroOp]) -> String {
    let mut out = String::from("[");
    for (i, op) in ops.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match op {
            MicroOp::Append { key, val } => {
                out.push_str("[\"append\",");
                out.push_str(&key.to_string());
                out.push(',');
                out.push_str(&val.to_string());
                out.push(']');
            }
            MicroOp::Read { key, list } => {
                out.push_str("[\"r\",");
                out.push_str(&key.to_string());
                out.push(',');
                match list {
                    None => out.push_str("null"),
                    Some(vals) => {
                        out.push('[');
                        for (j, v) in vals.iter().enumerate() {
                            if j > 0 {
                                out.push(',');
                            }
                            out.push_str(&v.to_string());
                        }
                        out.push(']');
                    }
                }
                out.push(']');
            }
        }
    }
    out.push(']');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::thread;

    /// GOAL: prove the JSON encoder produces exactly the schema elle-cli
    /// 0.1.11 expects (the E0 spike's locked format), not just "close
    /// enough". METHOD: script a tiny two-transaction history (one plain
    /// append, one read-then-append) and compare `write_json`'s file
    /// contents byte-for-byte against a hand-written expected string —
    /// including the `null` list on the unresolved invoke and the resolved
    /// `[1,2]` list on the ok.
    #[test]
    fn write_json_matches_expected_shape() {
        let recorder = HistoryRecorder::new();

        let t0 = recorder.invoke(0, vec![MicroOp::Append { key: 1, val: 1 }]);
        recorder.ok(t0, vec![MicroOp::Append { key: 1, val: 1 }]);

        let t1 = recorder.invoke(
            2,
            vec![
                MicroOp::Read { key: 1, list: None },
                MicroOp::Append { key: 1, val: 2 },
            ],
        );
        recorder.ok(
            t1,
            vec![
                MicroOp::Read {
                    key: 1,
                    list: Some(vec![1, 2]),
                },
                MicroOp::Append { key: 1, val: 2 },
            ],
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        recorder.write_json(&path).unwrap();
        let actual = std::fs::read_to_string(&path).unwrap();

        let expected = concat!(
            r#"[{"index":0,"process":0,"type":"invoke","value":[["append",1,1]]},"#,
            r#"{"index":1,"process":0,"type":"ok","value":[["append",1,1]]},"#,
            r#"{"index":2,"process":2,"type":"invoke","value":[["r",1,null],["append",1,2]]},"#,
            r#"{"index":3,"process":2,"type":"ok","value":[["r",1,[1,2]],["append",1,2]]}]"#,
        );
        assert_eq!(actual, expected);
        assert_eq!(recorder.event_count(), 4);
    }

    /// GOAL: prove the index sequencer is sound under real concurrency, not
    /// just in a single-threaded script. METHOD: 8 threads each run several
    /// invoke/ok round trips through one shared recorder with no external
    /// coordination — exactly the access pattern E2's workload runner will
    /// use. Afterwards: (a) every index 0..n appears exactly once, in
    /// strictly increasing storage order (the invariant `write_json` also
    /// re-checks), and (b) for every transaction, its invoke's index is
    /// strictly less than its own completion's index — the property Elle's
    /// inference actually depends on.
    #[test]
    fn concurrent_invoke_ok_indices_are_well_ordered() {
        let recorder = Arc::new(HistoryRecorder::new());
        let txns_per_thread = 5;

        let handles: Vec<_> = (0..8u32)
            .map(|process| {
                let recorder = Arc::clone(&recorder);
                thread::spawn(move || {
                    for i in 0..txns_per_thread {
                        let token = recorder.invoke(
                            process,
                            vec![MicroOp::Append {
                                key: u64::from(process),
                                val: i,
                            }],
                        );
                        recorder.ok(
                            token,
                            vec![MicroOp::Append {
                                key: u64::from(process),
                                val: i,
                            }],
                        );
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let events = recorder.events.lock().unwrap();
        assert_eq!(events.len(), 8 * txns_per_thread as usize * 2);
        for (position, event) in events.iter().enumerate() {
            assert_eq!(
                position, event.index,
                "indices must be unique and strictly increasing"
            );
        }

        // Each thread issues invoke/ok serially for its own process, so a
        // pending invoke index per process (never overwritten before its
        // matching ok consumes it) is enough to pair them up.
        let mut pending_invoke: HashMap<u32, usize> = HashMap::new();
        for event in events.iter() {
            match event.kind {
                EventKind::Invoke => {
                    let prior = pending_invoke.insert(event.process, event.index);
                    assert!(
                        prior.is_none(),
                        "a process must complete one txn before invoking the next"
                    );
                }
                EventKind::Ok => {
                    let invoke_index = pending_invoke
                        .remove(&event.process)
                        .expect("ok must follow a matching invoke for its process");
                    assert!(
                        invoke_index < event.index,
                        "invoke must precede its own completion"
                    );
                }
                EventKind::Fail => unreachable!("this test never calls fail()"),
            }
        }
    }

    /// GOAL: prove `fail` re-logs exactly what was invoked — no silent
    /// mutation of ops on the abort path. METHOD: invoke a read, fail it
    /// immediately, and check the stored fail event's ops are byte-identical
    /// to what was invoked (including the still-`None` read list, since a
    /// failed op was never observed).
    #[test]
    fn fail_relogs_invoked_ops_verbatim() {
        let recorder = HistoryRecorder::new();
        let ops = vec![MicroOp::Read { key: 5, list: None }];

        let token = recorder.invoke(1, ops.clone());
        recorder.fail(token);

        let events = recorder.events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].kind, EventKind::Fail);
        assert_eq!(events[1].ops, ops);
    }
}
