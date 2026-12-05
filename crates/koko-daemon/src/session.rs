use std::time::{Duration, Instant};

use iroh::EndpointId;
use koko_proto::{PeerKind, Scope};
use tokio::sync::watch;

/// How long the person's session survives with no open connection from their controller. A
/// controller that quit, crashed, slept or lost the network sends no `disconnect`, so the host
/// ends the session itself and the app can lock the screen. QUIC notices a dead connection after
/// its 20 second idle timeout; this adds time for the controller to reconnect after a hand-off.
pub(crate) const HUMAN_ABSENCE: Duration = Duration::from_secs(30);

/// The controllers currently allowed to use this host: at most one person and one agent.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Sessions {
    pub(crate) human: Option<EndpointId>,
    pub(crate) agent: Option<(EndpointId, Scope)>,
    /// Open remote connections from the person in `human`.
    pub(crate) human_connections: usize,
}

impl Sessions {
    pub(crate) fn human(peer: EndpointId) -> Self {
        Self {
            human: Some(peer),
            ..Self::default()
        }
    }

    /// Starts the person's session. Connections counted for an earlier person do not carry over.
    pub(crate) fn admit_human(&mut self, peer: EndpointId) {
        self.human = Some(peer);
        self.human_connections = 0;
    }

    pub(crate) fn scope(&self, peer: EndpointId) -> Option<Scope> {
        if self.human == Some(peer) {
            return Some(Scope::Human);
        }
        self.agent
            .filter(|(agent, _)| *agent == peer)
            .map(|(_, scope)| scope)
    }

    pub(crate) fn end(&mut self, peer: EndpointId) -> Option<PeerKind> {
        if self.human == Some(peer) {
            self.human = None;
            Some(PeerKind::Human)
        } else if self.agent.is_some_and(|(agent, _)| agent == peer) {
            self.agent = None;
            Some(PeerKind::Agent)
        } else {
            None
        }
    }
}

/// Counts one remote connection from the person while it stays open.
pub(crate) struct HumanPresence<'a> {
    sessions: &'a watch::Sender<Sessions>,
    peer: EndpointId,
    counted: bool,
}

impl<'a> HumanPresence<'a> {
    pub(crate) fn enter(sessions: &'a watch::Sender<Sessions>, peer: EndpointId) -> Self {
        let counted = sessions.send_if_modified(|sessions| {
            let person = sessions.human == Some(peer);
            if person {
                sessions.human_connections += 1;
            }
            person
        });
        Self {
            sessions,
            peer,
            counted,
        }
    }
}

impl Drop for HumanPresence<'_> {
    fn drop(&mut self) {
        if self.counted {
            let peer = self.peer;
            self.sessions.send_if_modified(|sessions| {
                let person = sessions.human == Some(peer) && sessions.human_connections > 0;
                if person {
                    sessions.human_connections -= 1;
                }
                person
            });
        }
    }
}

/// When the person in the current session was first seen with no open connection.
#[derive(Debug, Default)]
pub(crate) struct Absence(Option<(EndpointId, Instant)>);

impl Absence {
    /// Returns true once the person has had no connection for `limit`.
    pub(crate) fn expired(&mut self, sessions: &Sessions, now: Instant, limit: Duration) -> bool {
        let absent = sessions.human.filter(|_| sessions.human_connections == 0);
        let Some(peer) = absent else {
            self.0 = None;
            return false;
        };
        let since = match self.0 {
            Some((current, since)) if current == peer => since,
            _ => {
                self.0 = Some((peer, now));
                now
            }
        };
        now.duration_since(since) >= limit
    }
}

pub(crate) fn report_end(kind: PeerKind) {
    println!(
        "{}",
        match kind {
            PeerKind::Human => "Session closed",
            PeerKind::Agent => "Agent session closed",
        }
    );
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;

    #[test]
    fn only_a_person_without_connections_runs_out_of_time() {
        let person = SecretKey::generate().public();
        let (sessions, _) = watch::channel(Sessions::human(person));
        let mut absence = Absence::default();
        let start = Instant::now();
        let limit = Duration::from_secs(30);

        assert!(!absence.expired(&sessions.borrow(), start, limit));
        let presence = HumanPresence::enter(&sessions, person);
        assert_eq!(sessions.borrow().human_connections, 1);
        assert!(
            !absence.expired(&sessions.borrow(), start + limit * 2, limit),
            "an open connection keeps the session"
        );
        drop(presence);
        assert_eq!(sessions.borrow().human_connections, 0);
        let left = start + limit * 2;
        assert!(!absence.expired(&sessions.borrow(), left, limit));
        assert!(absence.expired(&sessions.borrow(), left + limit, limit));
    }

    #[test]
    fn connections_from_others_are_not_counted() {
        let person = SecretKey::generate().public();
        let agent = SecretKey::generate().public();
        let (sessions, _) = watch::channel(Sessions::human(person));
        let _agent = HumanPresence::enter(&sessions, agent);
        assert_eq!(sessions.borrow().human_connections, 0);

        let earlier = HumanPresence::enter(&sessions, person);
        let next = SecretKey::generate().public();
        sessions.send_modify(|sessions| sessions.admit_human(next));
        drop(earlier);
        assert_eq!(
            sessions.borrow().human_connections,
            0,
            "a closing connection from the previous person leaves the new count alone"
        );
    }
}
