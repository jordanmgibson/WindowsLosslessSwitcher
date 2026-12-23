use crate::{
    background_source::{self, BoundaryLink, Guard, Snap},
    contract::{self, Action, Command, Hold, Scope, State},
};
use apple_wrapper_probe::bridge_protocol::{BoundaryReport, Frame, VERSION, checked_rate};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

type Error = Box<dyn std::error::Error>;
const MAX_COMMAND_BYTES: u64 = 4096;

// The observer hook has its own 500 ms fail-open limit. A stalled pipe never
// stalls that hook or the native command thread: queued output is bounded.
fn emit(output: &SyncSender<Value>, value: Value, stop: &AtomicBool, link: &BoundaryLink) -> bool {
    if output.try_send(value).is_err() {
        stop.store(true, Ordering::Release);
        link.withdraw();
        return false;
    }
    true
}

fn read_commands(
    state: Arc<Mutex<State>>,
    link: Arc<BoundaryLink>,
    output: SyncSender<Value>,
    stop: Arc<AtomicBool>,
) {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    while !stop.load(Ordering::Acquire) {
        let mut bytes = Vec::new();
        let result = Read::by_ref(&mut input)
            .take(MAX_COMMAND_BYTES + 1)
            .read_until(b'\n', &mut bytes);
        match result {
            Ok(0) | Err(_) => break,
            Ok(_) if bytes.len() as u64 > MAX_COMMAND_BYTES => {
                emit(
                    &output,
                    json!({"event":"error","reason":"command_too_large"}),
                    &stop,
                    &link,
                );
                break;
            }
            Ok(_) => {}
        }
        let command = match serde_json::from_slice::<Command>(&bytes) {
            Ok(command) => command,
            Err(_) => {
                if !emit(
                    &output,
                    json!({"event":"error","reason":"invalid_command"}),
                    &stop,
                    &link,
                ) {
                    break;
                }
                continue;
            }
        };
        let action = {
            let mut current = state.lock().unwrap_or_else(|p| p.into_inner());
            let action = contract::validate(&current, &command, background_source::tick());
            let action = action.and_then(|action| {
                if !matches!(action, Action::Stop) {
                    background_source::verified_agent(command.agent_pid)
                        .map_err(|_| "agent_unavailable")?;
                    if background_source::process_created(command.agent_pid).ok()
                        != Some(command.agent_created)
                    {
                        return Err("agent_changed");
                    }
                }
                match action {
                    Action::Matched(hz) => {
                        link.set_matched(hz);
                    }
                    Action::Release(hold, matched) => {
                        // Re-read the actual active hold at command time. A queue can
                        // start again with the same creation epoch after the event.
                        let live = current_boundary(&link).ok_or("hold_not_current")?;
                        if live != hold {
                            return Err("hold_mismatch");
                        }
                        link.release(
                            hold.scope.queue_epoch,
                            hold.held_since_ms,
                            hold.held_since_qpc_us,
                            matched,
                            (hold.scope.agent_pid, hold.scope.agent_created),
                        );
                        current.held = None;
                    }
                    Action::Stop => {
                        stop.store(true, Ordering::Release);
                        link.withdraw();
                    }
                }
                Ok(())
            });
            action
        };
        let reply = match action {
            Ok(()) => {
                json!({"event":"ack","request_id":command.request_id,"command":command.command,"nonce":command.nonce})
            }
            Err(reason) => {
                json!({"event":"error","request_id":command.request_id,"reason":reason,"nonce":command.nonce})
            }
        };
        if !emit(&output, reply, &stop, &link) {
            break;
        }
    }
    // EOF is the parent-death signal, including before an agent exists.
    stop.store(true, Ordering::Release);
    link.withdraw();
}

fn hold(pid: u32, created: u64, report: BoundaryReport) -> Option<Hold> {
    (pid != 0
        && created != 0
        && report.held_epoch != 0
        && report.held_since_qpc_us != 0
        && apple_wrapper_probe::matching::RATES.contains(&report.held_hz))
    .then_some(Hold {
        scope: Scope {
            agent_pid: pid,
            agent_created: created,
            queue_epoch: report.held_epoch,
        },
        source_hz: report.held_hz,
        held_since_ms: report.held_since_ms,
        held_since_qpc_us: report.held_since_qpc_us,
    })
}
fn current_boundary(link: &BoundaryLink) -> Option<Hold> {
    match link.snapshot() {
        Snap::Serving(view) => hold(view.agent_pid, view.agent_created, view.boundary?),
        Snap::Busy => None,
        Snap::NotServing => {
            let frame = background_source::diagnostic_frame()?;
            hold(frame.agent_pid, frame.agent_created, frame.boundary?)
        }
    }
}

fn newest_start(link: &BoundaryLink) -> Option<(Scope, u64)> {
    let view = match link.snapshot() {
        Snap::Serving(view) => view,
        Snap::Busy => return None,
        Snap::NotServing => background_source::diagnostic_frame()?.into(),
    };
    let report = view.boundary?;
    (report.last_start_epoch != 0 && report.last_start_ms != 0).then_some((
        Scope {
            agent_pid: view.agent_pid,
            agent_created: view.agent_created,
            queue_epoch: report.last_start_epoch,
        },
        report.last_start_ms,
    ))
}

fn public_frame(frame: &Frame, nonce: u64) -> Value {
    let source_hz = checked_rate(frame, nonce, background_source::tick()).ok();
    json!({"version":VERSION,"nonce":nonce,"agent_pid":frame.agent_pid,"agent_created":frame.agent_created,
        "tick_ms":frame.tick_ms,"status":frame.status,"source_hz":source_hz,
        "queue_epoch":if source_hz.is_some() {frame.queue_epoch} else {0}})
}

fn control_scope(state: &State) -> Option<Value> {
    let scope = state.scope?;
    let held = state.latest_hold.filter(|held| held.scope == scope);
    Some(json!({"queue_epoch":scope.queue_epoch,
        "held_since_ms":held.map_or(0, |held| held.held_since_ms),
        "held_since_qpc_us":held.map_or(0, |held| held.held_since_qpc_us)}))
}

pub fn run() -> Result<(), Error> {
    let mut guard = Guard::start_with_boundary_hold(false)?;
    let nonce = guard.nonce();
    let link = guard.boundary_link().ok_or("boundary_link_unavailable")?;
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(State {
        nonce,
        ..Default::default()
    }));
    let (output, receiver) = mpsc::sync_channel::<Value>(64);
    let (writer_done_tx, writer_done_rx) = mpsc::channel();
    let writer_stop = stop.clone();
    let writer_link = link.clone();
    thread::spawn(move || {
        let stdout = io::stdout();
        let mut pipe = stdout.lock();
        for value in receiver {
            if serde_json::to_writer(&mut pipe, &value).is_err()
                || pipe.write_all(b"\n").is_err()
                || pipe.flush().is_err()
            {
                writer_stop.store(true, Ordering::Release);
                writer_link.withdraw();
                break;
            }
        }
        let _ = writer_done_tx.send(());
    });
    emit(
        &output,
        json!({"event":"hello","protocol":VERSION,"broker_protocol":1,"nonce":nonce}),
        &stop,
        &link,
    );
    {
        let state = state.clone();
        let link = link.clone();
        let output = output.clone();
        let stop = stop.clone();
        thread::spawn(move || read_commands(state, link, output, stop));
    }
    let mut admitted: Option<crate::apple_agent_identity::VerifiedAgent> = None;
    let mut last_agent = None;
    let mut last_hold = None;
    let mut next_frame = Instant::now();
    let mut unavailable = false;
    while !stop.load(Ordering::Acquire) {
        // Boundary notifications use shared memory plus its event, independently
        // of the slower complete metadata publication.
        if let Some(held) = current_boundary(&link) {
            let now = background_source::tick();
            let trusted = admitted
                .as_ref()
                .is_some_and(|agent| agent.created == held.scope.agent_created)
                && last_agent == Some((held.scope.agent_pid, held.scope.agent_created));
            if trusted && now >= held.held_since_ms && now - held.held_since_ms < 500 {
                {
                    let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
                    s.scope = Some(held.scope);
                    s.held = Some(held);
                    s.latest_hold = Some(held);
                    s.seen_ms = now;
                }
                if last_hold != Some(held) {
                    last_hold = Some(held);
                    emit(
                        &output,
                        json!({"event":"boundary","protocol":VERSION,"nonce":nonce,
                        "agent_pid":held.scope.agent_pid,"agent_created":held.scope.agent_created,
                        "queue_epoch":held.scope.queue_epoch,"source_hz":held.source_hz,"tick_ms":now,
                        "held_since_ms":held.held_since_ms,"held_since_qpc_us":held.held_since_qpc_us,
                        "via_shared":matches!(link.snapshot(),Snap::Serving(_))}),
                        &stop,
                        &link,
                    );
                }
            }
        } else {
            let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
            s.held = None;
            // Creation epochs need not increase with start order. Only the
            // observer's newest actual start can supersede an earlier hold.
            if let Some((start, started_ms)) = newest_start(&link)
                && s.scope.is_some_and(|scope| {
                    (scope.agent_pid, scope.agent_created) == (start.agent_pid, start.agent_created)
                })
                && s.latest_hold
                    .is_some_and(|held| held.scope != start && started_ms >= held.held_since_ms)
            {
                s.scope = Some(start);
                s.latest_hold = None;
            }
        }
        if Instant::now() >= next_frame {
            next_frame = Instant::now() + Duration::from_millis(50);
            let frame = background_source::diagnostic_frame()
                .filter(|f| !matches!(f.status.as_str(), "stopped" | "stop_failed" | "stopping"));
            let frame = frame.filter(|f| {
                let identity = (f.agent_pid, f.agent_created);
                if last_agent != Some(identity) {
                    admitted = crate::apple_agent_identity::VerifiedAgent::open(f.agent_pid)
                        .ok()
                        .filter(|agent| agent.created == f.agent_created);
                }
                admitted
                    .as_ref()
                    .is_some_and(|agent| agent.created == f.agent_created && agent.verify().is_ok())
            });
            if let Some(frame) = frame {
                let agent = (frame.agent_pid, frame.agent_created);
                let rate = checked_rate(&frame, nonce, background_source::tick()).ok();
                let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
                if last_agent != Some(agent) {
                    link.set_matched(0);
                    link.reset_released();
                    s.latest_hold = None;
                    s.held = None;
                    last_hold = None;
                    s.scope = Some(Scope {
                        agent_pid: agent.0,
                        agent_created: agent.1,
                        queue_epoch: if rate.is_some() { frame.queue_epoch } else { 0 },
                    });
                    emit(
                        &output,
                        json!({"event":"ready","protocol":VERSION,"broker_protocol":1,"nonce":nonce,
                        "agent_pid":agent.0,"agent_created":agent.1,"queue_epoch":s.scope.unwrap().queue_epoch,
                        "control_scope":control_scope(&s)}),
                        &stop,
                        &link,
                    );
                }
                // A metadata file can still describe the previous running song
                // while a start is held. Preserve the newer exact hold scope.
                if s.latest_hold.is_none()
                    || (rate.is_some()
                        && s.latest_hold
                            .is_some_and(|h| h.scope.queue_epoch == frame.queue_epoch))
                {
                    s.scope = Some(Scope {
                        agent_pid: agent.0,
                        agent_created: agent.1,
                        queue_epoch: if rate.is_some() { frame.queue_epoch } else { 0 },
                    });
                }
                s.checked_source_hz = rate;
                s.seen_ms = frame.tick_ms;
                let control_scope = control_scope(&s);
                drop(s);
                last_agent = Some(agent);
                unavailable = false;
                emit(
                    &output,
                    json!({"event":"frame","protocol":VERSION,"nonce":nonce,"frame":public_frame(&frame,nonce),
                        "control_scope":control_scope}),
                    &stop,
                    &link,
                );
            } else {
                link.set_matched(0);
                let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
                s.scope = None;
                s.held = None;
                s.latest_hold = None;
                s.checked_source_hz = None;
                s.seen_ms = 0;
                drop(s);
                admitted = None;
                last_agent = None;
                last_hold = None;
                if !unavailable {
                    unavailable = true;
                    emit(
                        &output,
                        json!({"event":"unavailable","protocol":VERSION,"nonce":nonce,
                        "reason":"no_fresh_verified_observer_or_unsupported_build"}),
                        &stop,
                        &link,
                    );
                }
            }
        }
        link.wait_for_hold(2);
    }
    link.withdraw();
    let verified = guard.stop_observing().is_ok();
    let _ = output
        .try_send(json!({"event":"stopped","protocol":VERSION,"nonce":nonce,"verified":verified}));
    drop(output);
    // Do not join a reader blocked in a dead parent's pipe or a blocked writer.
    let _ = writer_done_rx.recv_timeout(Duration::from_millis(50));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn command_scope_preserves_a_new_hold_while_metadata_describes_the_old_queue() {
        let frame: Frame = serde_json::from_value(json!({"version":VERSION,"nonce":9,"agent_pid":7,"agent_created":8,
            "tick_ms":background_source::tick(),"active_queues":1,"source_hz":96000,"codec":u32::from_be_bytes(*b"qlac"),
            "queue_epoch":3,"status":"running"})).unwrap();
        let scope = Scope {
            agent_pid: 7,
            agent_created: 8,
            queue_epoch: 5,
        };
        let mut state = State {
            scope: Some(scope),
            latest_hold: Some(Hold {
                scope,
                source_hz: 44100,
                held_since_ms: 1000,
                held_since_qpc_us: 2000,
            }),
            ..Default::default()
        };
        let event = json!({"frame":public_frame(&frame,9),"control_scope":control_scope(&state)});
        assert_eq!(event["frame"]["queue_epoch"], 3);
        assert_eq!(
            event["control_scope"],
            json!({"queue_epoch":5,"held_since_ms":1000,"held_since_qpc_us":2000})
        );
        state.scope.as_mut().unwrap().queue_epoch = 6;
        assert_eq!(
            control_scope(&state).unwrap(),
            json!({"queue_epoch":6,"held_since_ms":0,"held_since_qpc_us":0})
        );
    }
    #[test]
    fn sanitized_frames_never_expose_diagnostics_or_raw_encoded_depth() {
        let frame: Frame = serde_json::from_value(json!({"version":VERSION,"nonce":9,"agent_pid":7,"agent_created":8,
            "tick_ms":background_source::tick(),"active_queues":1,"source_hz":96000,"codec":u32::from_be_bytes(*b"qlac"),
            "queue_epoch":3,"status":"running"})).unwrap();
        let value = public_frame(&frame, 9);
        assert_eq!(value["source_hz"], 96000);
        assert_eq!(value.as_object().unwrap().len(), 8);
        for key in [
            "codec",
            "encoded_format",
            "precision",
            "library_result",
            "library_fetch",
            "tap",
            "bits_per_channel",
        ] {
            assert!(value.get(key).is_none());
        }
    }
}
