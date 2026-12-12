//! What a coding agent says it's doing with OSC 7501 (Codex does):
//! `state=working`, `state=idle`, `state=blocked:…:id=<id>` while it waits
//! for an answer, and `state=clear:id=<id>` once it got it.

use crate::osc::OscScan;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reported {
    Working,
    Idle,
    Blocked,
}

pub struct AgentState {
    scan: OscScan,
    /// The last state it reported, if it ever did.
    pub reported: Option<Reported>,
}

impl AgentState {
    pub fn new() -> Self {
        Self { scan: OscScan::new(), reported: None }
    }

    pub fn advance(&mut self, bytes: &[u8]) {
        let reported = &mut self.reported;
        self.scan.advance(bytes, |osc| {
            let Some(fields) = osc.strip_prefix(b"7501;state=") else { return };
            let state = fields.split(|&byte| byte == b':').next().unwrap_or_default();
            match state {
                b"working" => *reported = Some(Reported::Working),
                b"idle" => *reported = Some(Reported::Idle),
                b"blocked" => *reported = Some(Reported::Blocked),
                // Answered: it carries on, until it says otherwise.
                b"clear" if *reported == Some(Reported::Blocked) => *reported = Some(Reported::Working),
                _ => {}
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_the_states_across_split_reads() {
        let output = "\x1b]7501;state=working:app=codex\x07work\x1b]0;title\x07\
                      \x1b]7501;state=blocked:app=codex:kind=permission:id=a/b\x07\
                      \x1b]7501;state=clear:id=a/b\x1b\\";
        for split in 0..output.len() {
            let mut state = AgentState::new();
            state.advance(&output.as_bytes()[..split]);
            state.advance(&output.as_bytes()[split..]);
            assert_eq!(state.reported, Some(Reported::Working), "split at {split}");
        }
        let mut state = AgentState::new();
        state.advance(b"\x1b]7501;state=blocked:app=codex:kind=permission:id=x\x07");
        assert_eq!(state.reported, Some(Reported::Blocked));
        state.advance(b"\x1b]7501;state=clear:id=x\x07\x1b]7501;state=idle:app=codex\x07");
        assert_eq!(state.reported, Some(Reported::Idle));
    }
}
