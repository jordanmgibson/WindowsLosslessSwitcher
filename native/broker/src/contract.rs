//! Bounded, identity-bound metadata controller contract; contains no device operations.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scope {
    pub agent_pid: u32,
    pub agent_created: u64,
    pub queue_epoch: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hold {
    pub scope: Scope,
    pub source_hz: u32,
    pub held_since_ms: u64,
    pub held_since_qpc_us: u64,
}
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Matched,
    Release,
    Stop,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub command: Operation,
    pub nonce: u64,
    pub agent_pid: u32,
    pub agent_created: u64,
    pub queue_epoch: u64,
    #[serde(default)]
    pub held_since_ms: u64,
    #[serde(default)]
    pub held_since_qpc_us: u64,
    pub source_hz: Option<u32>,
    pub matched_source_hz: Option<u32>,
    pub request_id: Option<u64>,
}
impl Command {
    pub fn scope(&self) -> Scope {
        Scope {
            agent_pid: self.agent_pid,
            agent_created: self.agent_created,
            queue_epoch: self.queue_epoch,
        }
    }
}
#[derive(Default)]
pub struct State {
    pub nonce: u64,
    pub scope: Option<Scope>,
    pub held: Option<Hold>,
    pub latest_hold: Option<Hold>,
    pub checked_source_hz: Option<u32>,
    pub seen_ms: u64,
}
pub enum Action {
    Matched(u32),
    Release(Hold, Option<u32>),
    Stop,
}

pub fn validate(state: &State, command: &Command, now: u64) -> Result<Action, &'static str> {
    if command.nonce == 0 || command.nonce != state.nonce {
        return Err("session_mismatch");
    }
    let scope = command.scope();
    let expected = state.scope.unwrap_or(Scope {
        agent_pid: 0,
        agent_created: 0,
        queue_epoch: 0,
    });
    // Stop never writes an output or resumes media. It remains usable before the first agent.
    if command.command == Operation::Stop {
        if scope != expected {
            return Err("scope_mismatch");
        }
        if command.source_hz.is_some() || command.matched_source_hz.is_some() {
            return Err("unexpected_rate");
        }
        return Ok(Action::Stop);
    }
    // Revoking confidence cannot grant a switch or release a start. Accept a
    // delayed disarm for this process instance even after its queue changed.
    if command.command == Operation::Matched && command.source_hz == Some(0) {
        if state.scope.is_none()
            || (scope.agent_pid, scope.agent_created)
                != (expected.agent_pid, expected.agent_created)
        {
            return Err("scope_mismatch");
        }
        if command.matched_source_hz.is_some() {
            return Err("unexpected_rate");
        }
        return Ok(Action::Matched(0));
    }
    if state.scope.is_none() || scope != expected {
        return Err("scope_mismatch");
    }
    if state.seen_ms == 0 || state.seen_ms > now || now - state.seen_ms > 1500 {
        return Err("source_unavailable");
    }
    match command.command {
        Operation::Matched => {
            if command.matched_source_hz.is_some() {
                return Err("unexpected_rate");
            }
            if let Some(hold) = state.latest_hold {
                if hold.scope == scope
                    && (command.held_since_ms != hold.held_since_ms
                        || command.held_since_qpc_us != hold.held_since_qpc_us)
                {
                    return Err("hold_mismatch");
                }
            } else if command.held_since_ms != 0 || command.held_since_qpc_us != 0 {
                return Err("hold_mismatch");
            }
            let hz = command.source_hz.ok_or("source_hz_required")?;
            // The initial arm reports the verified current output rate; it need not
            // equal a not-yet-started source. Zero always disarms.
            if hz != 0 && !apple_wrapper_probe::matching::RATES.contains(&hz) {
                return Err("unsupported_rate");
            }
            Ok(Action::Matched(hz))
        }
        Operation::Release => {
            if command.source_hz.is_some() {
                return Err("unexpected_rate");
            }
            let hold = state.held.ok_or("hold_not_current")?;
            if hold.scope != scope
                || hold.held_since_ms != command.held_since_ms
                || hold.held_since_qpc_us != command.held_since_qpc_us
                || hold.held_since_qpc_us == 0
            {
                return Err("hold_mismatch");
            }
            if now < hold.held_since_ms || now - hold.held_since_ms >= 500 {
                return Err("hold_expired");
            }
            if command
                .matched_source_hz
                .is_some_and(|hz| hz != 0 && hz != hold.source_hz)
            {
                return Err("rate_does_not_match_hold");
            }
            Ok(Action::Release(hold, command.matched_source_hz))
        }
        Operation::Stop => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn command(op: Operation) -> Command {
        Command {
            command: op,
            nonce: 9,
            agent_pid: 7,
            agent_created: 8,
            queue_epoch: 3,
            held_since_ms: 1000,
            held_since_qpc_us: 20,
            source_hz: None,
            matched_source_hz: None,
            request_id: None,
        }
    }
    fn state() -> State {
        let hold = Hold {
            scope: command(Operation::Release).scope(),
            source_hz: 96000,
            held_since_ms: 1000,
            held_since_qpc_us: 20,
        };
        State {
            nonce: 9,
            scope: Some(hold.scope),
            held: Some(hold),
            latest_hold: Some(hold),
            checked_source_hz: None,
            seen_ms: 1100,
        }
    }
    #[test]
    fn release_binds_session_process_and_same_epoch_restarts() {
        let s = state();
        let mut c = command(Operation::Release);
        assert!(matches!(
            validate(&s, &c, 1100),
            Ok(Action::Release(_, None))
        ));
        c.held_since_qpc_us += 1;
        assert_eq!(validate(&s, &c, 1100).err(), Some("hold_mismatch"));
        c = command(Operation::Release);
        c.agent_created += 1;
        assert_eq!(validate(&s, &c, 1100).err(), Some("scope_mismatch"));
        c = command(Operation::Release);
        c.nonce += 1;
        assert_eq!(validate(&s, &c, 1100).err(), Some("session_mismatch"));
    }
    #[test]
    fn expired_wrong_rate_and_old_scope_never_release_or_arm() {
        let s = state();
        let mut c = command(Operation::Release);
        assert_eq!(validate(&s, &c, 1500).err(), Some("hold_expired"));
        c.matched_source_hz = Some(44100);
        assert_eq!(
            validate(&s, &c, 1100).err(),
            Some("rate_does_not_match_hold")
        );
        c = command(Operation::Matched);
        c.source_hz = Some(48000);
        c.queue_epoch += 1;
        assert_eq!(validate(&s, &c, 1100).err(), Some("scope_mismatch"));
    }
    #[test]
    fn arm_and_disarm_allow_only_supported_output_rates() {
        let s = state();
        let mut c = command(Operation::Matched);
        for hz in [0, 44100, 48000, 96000, 192000] {
            c.source_hz = Some(hz);
            assert!(matches!(validate(&s, &c, 1100), Ok(Action::Matched(v)) if v == hz));
        }
        c.source_hz = Some(384000);
        assert_eq!(validate(&s, &c, 1100).err(), Some("unsupported_rate"));
    }
    #[test]
    fn delayed_disarm_revokes_only_the_same_process_instance() {
        let mut s = state();
        s.seen_ms = 0;
        let mut c = command(Operation::Matched);
        c.source_hz = Some(0);
        c.queue_epoch = 999;
        c.held_since_ms = 999;
        c.held_since_qpc_us = 999;
        assert!(matches!(validate(&s, &c, 5000), Ok(Action::Matched(0))));
        c.agent_created += 1;
        assert_eq!(validate(&s, &c, 5000).err(), Some("scope_mismatch"));
        c.agent_created -= 1;
        c.nonce += 1;
        assert_eq!(validate(&s, &c, 5000).err(), Some("session_mismatch"));
    }
    #[test]
    fn lower_creation_epoch_can_be_newest_start() {
        let mut s = state();
        let mut c = command(Operation::Release);
        s.scope.as_mut().unwrap().queue_epoch = 1;
        s.held.as_mut().unwrap().scope.queue_epoch = 1;
        c.queue_epoch = 1;
        assert!(validate(&s, &c, 1100).is_ok());
    }
    #[test]
    fn unknown_commands_and_fields_are_rejected() {
        assert!(
            serde_json::from_str::<Command>(
                r#"{"command":"inject","nonce":9,"agent_pid":7,"agent_created":8,"queue_epoch":3}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<Command>(r#"{"command":"stop","nonce":9,"agent_pid":7,"agent_created":8,"queue_epoch":3,"probe_tap":true}"#).is_err());
    }
}
