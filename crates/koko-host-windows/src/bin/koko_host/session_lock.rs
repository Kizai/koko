use koko_host_windows::Event;

/// Decides when the end of a remote session locks this computer. A person who ends the session
/// from this computer is at it, so that end does not lock. When the person leaves while an agent
/// is still working, the lock waits until the agent leaves too.
#[derive(Debug, Default)]
pub(super) struct SessionLock {
    person: bool,
    agent: bool,
    ending_here: bool,
    after_agent: bool,
}

impl SessionLock {
    /// Returns true when this event should lock the computer now.
    pub(super) fn observe(&mut self, event: &Event) -> bool {
        match event {
            Event::PairApproved => {
                self.person = true;
                self.after_agent = false;
                false
            }
            Event::AgentSession { .. } => {
                self.agent = true;
                false
            }
            Event::SessionClosed => {
                self.person = false;
                if std::mem::take(&mut self.ending_here) {
                    false
                } else if self.agent {
                    self.after_agent = true;
                    false
                } else {
                    true
                }
            }
            Event::AgentSessionClosed => {
                self.agent = false;
                std::mem::take(&mut self.after_agent)
            }
            _ => false,
        }
    }

    /// The person at this computer asked to end the remote session.
    pub(super) fn end_here(&mut self) {
        self.ending_here = self.person;
    }

    pub(super) fn in_session(&self) -> bool {
        self.person || self.agent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent() -> Event {
        Event::AgentSession {
            peer: "peer".to_owned(),
            name: "Claude".to_owned(),
            scope: koko_proto::Scope::AgentSafe,
        }
    }

    #[test]
    fn the_person_leaving_locks_unless_they_ended_it_here() {
        let mut lock = SessionLock::default();
        assert!(!lock.observe(&Event::PairApproved));
        assert!(lock.in_session());
        assert!(lock.observe(&Event::SessionClosed));
        assert!(!lock.in_session());

        lock.observe(&Event::PairApproved);
        lock.end_here();
        assert!(!lock.observe(&Event::SessionClosed));
        lock.observe(&Event::PairApproved);
        assert!(
            lock.observe(&Event::SessionClosed),
            "ending one session here does not spare the next"
        );
    }

    #[test]
    fn a_working_agent_delays_the_lock_until_it_leaves() {
        let mut lock = SessionLock::default();
        lock.observe(&Event::PairApproved);
        lock.observe(&agent());
        assert!(!lock.observe(&Event::SessionClosed));
        assert!(lock.in_session());
        assert!(lock.observe(&Event::AgentSessionClosed));

        lock.observe(&agent());
        assert!(
            !lock.observe(&Event::AgentSessionClosed),
            "an agent alone does not lock"
        );
    }
}
