use koko_host_windows::{Command, DesktopRequest, Event};
use koko_input::keyboard::{Set1ScanCode, windows_to_mac_key};
use koko_proto::RemoteReply;
use serde::Deserialize;
use serde_json::{Map, Value, json};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(super) enum Action {
    Approve { id: u64, remember: bool },
    Decline { id: u64 },
    EndSession,
    EndAgent,
    RefreshCode,
    CustomCode { value: String },
    ClipboardReply { id: u64, reply: RemoteReply },
    ForgetTrusted,
}

impl Action {
    pub(super) fn command(&self, pending: &mut Option<u64>) -> Option<Command<'_>> {
        Some(match *self {
            Self::Approve { id, remember } if *pending == Some(id) => {
                *pending = None;
                if remember {
                    Command::Remember(id, None)
                } else {
                    Command::Approve(id, None)
                }
            }
            Self::Decline { id } if *pending == Some(id) => {
                *pending = None;
                Command::Decline(id)
            }
            Self::Approve { .. } | Self::Decline { .. } => return None,
            Self::EndSession => Command::EndSession,
            Self::EndAgent => Command::EndAgent,
            Self::RefreshCode => Command::RefreshCode,
            Self::CustomCode { ref value } => Command::CustomCode(value),
            Self::ClipboardReply { .. } => return None,
            Self::ForgetTrusted => Command::ForgetTrusted,
        })
    }
}

pub(super) fn clipboard_request(request: &DesktopRequest, sequence: Option<u32>) {
    let mut data =
        serde_json::to_value(&request.command).expect("clipboard request can be serialized");
    data["event"] = "clipboard".into();
    data["id"] = request.id.into();
    if let Some(sequence) = sequence {
        data["sequence"] = sequence.into();
    }
    println!("{data}");
}

pub(super) fn report(event: &Event) {
    use Event::*;
    let data = match event {
        Listening(address) => json!({"event":"listening", "address":address}),
        DeviceId(id) => json!({"event":"device_id", "value":id}),
        TrustedDevices(count) => json!({"event":"trusted", "count":count}),
        PairCode(code) => json!({"event":"code", "value":code.expose()}),
        PairInvite(invite) => json!({"event":"invite", "value":invite.expose()}),
        PairRequest { id, peer, details } => json!({
            "event":"pair_request", "id":id, "peer":peer, "name":details.name,
            "kind":details.kind, "scope":details.scope,
        }),
        PairApproved => json!({"event":"connected"}),
        PairDeclined | PairRequestEnded => json!({"event":"pair_ended"}),
        SessionClosed => json!({"event":"disconnected"}),
        PairCodeLocked => json!({"event":"code_locked"}),
        CustomCodeRejected => json!({"event":"custom_code_rejected"}),
        AgentSession { name, .. } => json!({"event":"agent_connected", "name":name}),
        AgentSessionClosed => json!({"event":"agent_disconnected"}),
        _ => return,
    };
    println!("{data}");
}

pub(super) fn keyboard_map() -> Value {
    let mut keys = Map::new();
    for make in 1..=0x7f {
        for extended in [false, true] {
            let vk = if make == 0x45 { 0x90 } else { 0 };
            if let Some(code) = windows_to_mac_key(vk, Some(Set1ScanCode { make, extended })) {
                let index = u16::from(make) | if extended { 0x100 } else { 0 };
                keys.insert(index.to_string(), code.into());
            }
        }
    }
    Value::Object(keys)
}
