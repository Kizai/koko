use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use iroh::{
    EndpointId,
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use koko_p2p::clipboard;
use koko_proto::{
    APPROVAL_TIMEOUT, CLIPBOARD_ERROR, CLIPBOARD_MANIFEST, ClipboardManifest, HumanResult,
    MAX_REMOTE_REPLY, MAX_REMOTE_REQUEST, OUTBOX_WAIT, PeerKind, RemoteCommand, RemoteReply, Scope,
    VIDEO_ERROR, feedback_length, valid_remote_command,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, MutexGuard, mpsc, oneshot, watch};

use std::sync::Arc;

use crate::arbiter::Arbiter;
use crate::audit::Audit;
use crate::outbox::Outbox;
use crate::session::{HumanPresence, Sessions, report_end};

pub(crate) struct DesktopRequest {
    command: RemoteCommand,
    reply: oneshot::Sender<RemoteReply>,
    video_socket: Option<String>,
    from: Origin,
}

/// Who sent a desktop request, so the app can apply the agent policy to agents only.
#[derive(Clone, Copy, PartialEq)]
enum Origin {
    Person,
    Agent,
    /// An agent input the person at the host already allowed.
    ApprovedAgent,
}

#[derive(Clone, Debug)]
pub(crate) struct AppDesktop(mpsc::Sender<DesktopRequest>);

#[derive(Default)]
pub(crate) struct AppDesktopRequests {
    number: u64,
    pending: HashMap<u64, oneshot::Sender<RemoteReply>>,
}

impl AppDesktop {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<DesktopRequest>) {
        let (send, receive) = mpsc::channel(8);
        (Self(send), receive)
    }

    async fn run(&self, command: RemoteCommand) -> RemoteReply {
        self.request(command, None, Origin::Person).await
    }

    async fn request(
        &self,
        command: RemoteCommand,
        video_socket: Option<String>,
        from: Origin,
    ) -> RemoteReply {
        let (reply, response) = oneshot::channel();
        let clipboard = matches!(
            command,
            RemoteCommand::ClipboardRead { .. }
                | RemoteCommand::ClipboardTarget { .. }
                | RemoteCommand::ClipboardPublish { .. }
        );
        match tokio::time::timeout(command.desktop_timeout(), async {
            self.0
                .send(DesktopRequest {
                    command,
                    reply,
                    video_socket,
                    from,
                })
                .await
                .ok()?;
            response.await.ok()
        })
        .await
        {
            Ok(Some(reply)) => reply,
            Err(_) if clipboard => RemoteReply::error("clipboard_timeout"),
            _ => RemoteReply::error("desktop_unavailable"),
        }
    }
}

impl AppDesktopRequests {
    pub(crate) fn request(&mut self, request: DesktopRequest) {
        self.pending.retain(|_, reply| !reply.is_closed());
        if request.reply.is_closed() {
            return;
        }
        self.number += 1;
        let mut command =
            serde_json::to_value(&request.command).expect("desktop command is serializable");
        if let Some(socket) = request.video_socket {
            command["video_socket"] = socket.into();
        }
        if request.from != Origin::Person {
            command["actor"] = "agent".into();
        }
        if request.from == Origin::ApprovedAgent {
            command["approved"] = true.into();
        }
        println!("Desktop request: {} {command}", self.number);
        self.pending.insert(self.number, request.reply);
    }

    pub(crate) fn reply(&mut self, line: &str) {
        let Some((number, json)) = line.split_once(' ') else {
            return;
        };
        let Ok(number) = number.parse() else {
            return;
        };
        if let Some(request) = self.pending.remove(&number) {
            let reply = if json.len() <= MAX_REMOTE_REPLY {
                serde_json::from_str(json)
                    .unwrap_or_else(|_| RemoteReply::error("desktop_unavailable"))
            } else {
                RemoteReply::error("capture_failed")
            };
            let _ = request.send(reply);
        }
    }
}

#[derive(Debug)]
pub(crate) struct RemoteHost {
    pub(crate) sessions: watch::Sender<Sessions>,
    pub(crate) app_desktop: Option<AppDesktop>,
    pub(crate) arbiter: Arc<Arbiter>,
    pub(crate) audit: Option<Audit>,
    pub(crate) outbox: Arc<Outbox>,
    pub(crate) pointer: Mutex<()>,
    #[cfg(any(unix, windows))]
    pub(crate) video: Arc<MediaSlot>,
    #[cfg(any(unix, windows))]
    pub(crate) audio: Arc<MediaSlot>,
}

/// How long a new media request waits for the stream it replaces to wind down.
#[cfg(any(unix, windows))]
const MEDIA_HANDOVER: Duration = Duration::from_secs(2);

/// The one live stream of a media kind. A newer request from the same controller replaces the
/// current stream at once, so switching displays never waits for the old stream to time out.
/// Another controller's request is still refused while the stream is in use.
#[cfg(any(unix, windows))]
#[derive(Debug, Default)]
pub(crate) struct MediaSlot {
    active: Mutex<()>,
    current: std::sync::Mutex<Option<(EndpointId, Arc<tokio::sync::Notify>)>>,
}

#[cfg(any(unix, windows))]
impl MediaSlot {
    /// Makes `peer`'s new stream the current one, ending `peer`'s previous stream first.
    /// Returns None while another controller's stream is live.
    async fn claim(&self, peer: EndpointId) -> Option<(MutexGuard<'_, ()>, MediaTurn<'_>)> {
        let previous = self.current.lock().unwrap().clone();
        if let Some((owner, stop)) = previous {
            if owner != peer {
                return None;
            }
            stop.notify_one();
        }
        let active = tokio::time::timeout(MEDIA_HANDOVER, self.active.lock())
            .await
            .ok()?;
        let stop = Arc::new(tokio::sync::Notify::new());
        *self.current.lock().unwrap() = Some((peer, stop.clone()));
        Some((active, MediaTurn { slot: self, stop }))
    }
}

/// Forgets the current stream when it ends, unless a newer one already took its place.
#[cfg(any(unix, windows))]
struct MediaTurn<'a> {
    slot: &'a MediaSlot,
    stop: Arc<tokio::sync::Notify>,
}

#[cfg(any(unix, windows))]
impl Drop for MediaTurn<'_> {
    fn drop(&mut self) {
        let mut current = self.slot.current.lock().unwrap();
        if current
            .as_ref()
            .is_some_and(|(_, stop)| Arc::ptr_eq(stop, &self.stop))
        {
            *current = None;
        }
    }
}

impl ProtocolHandler for RemoteHost {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let _presence = HumanPresence::enter(&self.sessions, connection.remote_id());
        let mut pointer = None;
        let result = self.serve(&connection, &mut pointer).await;
        if pointer.is_some() {
            println!("Pointer closed");
        }
        result
    }
}

impl RemoteHost {
    async fn serve<'a>(
        &'a self,
        connection: &Connection,
        pointer: &mut Option<MutexGuard<'a, ()>>,
    ) -> Result<(), AcceptError> {
        let peer = connection.remote_id();
        let authorization = self.sessions.subscribe();
        let Some(scope) = authorization.borrow().scope(peer) else {
            connection.close(1u32.into(), b"peer not authorized");
            return Ok(());
        };
        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            let (bytes, body) = read_header(&mut recv).await?;
            if authorization.borrow().scope(peer) != Some(scope) {
                connection.close(1u32.into(), b"peer not authorized");
                return Ok(());
            }
            let command = serde_json::from_slice::<RemoteCommand>(&bytes);
            let audited = match (&self.audit, &command) {
                (Some(_), Ok(command)) if scope != Scope::Human => Some(command.clone()),
                _ => None,
            };
            let mut approved = false;
            let reply = match command {
                Ok(command) if !command.allowed_for(scope) => RemoteReply::error("scope_denied"),
                Ok(command @ RemoteCommand::ClipboardPull { .. })
                    if valid_remote_command(&command) =>
                {
                    let RemoteCommand::ClipboardPull { transfer } = command else {
                        unreachable!("matched above")
                    };
                    self.arbiter.human_input();
                    tokio::select! {
                        biased;
                        _ = revoked(&authorization, peer, scope) => {
                            connection.close(1u32.into(), b"peer not authorized");
                            return Ok(());
                        }
                        _ = send.stopped() => continue,
                        result = self.serve_pull(transfer, &mut send) => result?,
                    }
                    let _ = send.finish();
                    continue;
                }
                Ok(command @ RemoteCommand::ClipboardPush { .. })
                    if valid_remote_command(&command) =>
                {
                    let RemoteCommand::ClipboardPush { transfer, manifest } = command else {
                        unreachable!("matched above")
                    };
                    self.arbiter.human_input();
                    tokio::select! {
                        biased;
                        _ = revoked(&authorization, peer, scope) => {
                            connection.close(1u32.into(), b"peer not authorized");
                            return Ok(());
                        }
                        reply = self.serve_push(transfer, manifest, body, &mut recv) => reply,
                    }
                }
                Ok(RemoteCommand::OutboxWait) => tokio::select! {
                    biased;
                    _ = revoked(&authorization, peer, scope) => {
                        connection.close(1u32.into(), b"peer not authorized");
                        return Ok(());
                    }
                    offers = self.outbox.wait(OUTBOX_WAIT) => RemoteReply::Outbox { offers },
                },
                Ok(command @ RemoteCommand::OutboxPull { .. })
                    if valid_remote_command(&command) =>
                {
                    let RemoteCommand::OutboxPull { offer } = command else {
                        unreachable!("matched above")
                    };
                    let outcome = match self.outbox.take(&offer) {
                        Some(paths) => tokio::select! {
                            biased;
                            _ = revoked(&authorization, peer, scope) => {
                                connection.close(1u32.into(), b"peer not authorized");
                                return Ok(());
                            }
                            outcome = send_items(&mut send, None, paths) => outcome?,
                        },
                        None => {
                            send_clipboard_error(&mut send, "outbox_gone").await?;
                            Err("outbox_gone".to_owned())
                        }
                    };
                    match outcome {
                        Ok(()) => println!("Outbox sent {offer}"),
                        Err(code) => println!("Outbox failed {offer} {code}"),
                    }
                    let _ = send.finish();
                    continue;
                }
                Ok(command @ (RemoteCommand::Video { .. } | RemoteCommand::Audio { .. })) => {
                    // Frame acknowledgements arrive on the rest of the request stream.
                    let feedback = matches!(
                        command,
                        RemoteCommand::Video { feedback: true, .. }
                            | RemoteCommand::Audio { feedback: true, .. }
                    )
                    .then_some((body, recv));
                    let auth = authorization.clone();
                    let conn = connection.clone();
                    let app = self.app_desktop.clone();
                    #[cfg(any(unix, windows))]
                    let slot = if matches!(command, RemoteCommand::Audio { .. }) {
                        self.audio.clone()
                    } else {
                        self.video.clone()
                    };
                    tokio::spawn(async move {
                        tokio::select! {
                            biased;
                            _ = revoked(&auth, peer, scope) => {
                                conn.close(1u32.into(), b"peer not authorized");
                                return;
                            }
                            _ = send.stopped() => return,
                            result = RemoteHost::serve_media(
                                command,
                                app,
                                peer,
                                #[cfg(any(unix, windows))]
                                slot,
                                &mut send,
                                &conn,
                                feedback,
                            ) => {
                                let _ = result;
                            }
                        }
                        let _ = send.finish();
                    });
                    continue;
                }
                Ok(RemoteCommand::Disconnect) => {
                    let mut ended = None;
                    self.sessions.send_if_modified(|sessions| {
                        ended = sessions.end(peer);
                        ended.is_some()
                    });
                    if let Some(kind) = ended {
                        report_end(kind);
                        match kind {
                            PeerKind::Agent => self.arbiter.reset(),
                            PeerKind::Human => self.outbox.clear(),
                        }
                    }
                    RemoteReply::Ok
                }
                Ok(RemoteCommand::ReleaseControl) => {
                    self.arbiter.release();
                    RemoteReply::Ok
                }
                Ok(command @ RemoteCommand::RequestHuman { .. })
                    if valid_remote_command(&command) =>
                {
                    let RemoteCommand::RequestHuman { reason, timeout_s } = command else {
                        unreachable!("matched above")
                    };
                    match self.arbiter.request_help() {
                        Err(code) => RemoteReply::error(code),
                        Ok(answer) => {
                            println!(
                                "Agent help: {}",
                                serde_json::json!({"reason": reason.trim(), "timeout_s": timeout_s})
                            );
                            tokio::select! {
                                biased;
                                _ = revoked(&authorization, peer, scope) => {
                                    self.arbiter.reset();
                                    connection.close(1u32.into(), b"peer not authorized");
                                    return Ok(());
                                }
                                answer = tokio::time::timeout(
                                    Duration::from_secs(timeout_s.into()),
                                    answer,
                                ) => match answer {
                                    Ok(Ok((result, note))) => RemoteReply::Human { result, note },
                                    // The request was withdrawn because the session ended.
                                    Ok(Err(_)) => RemoteReply::error("desktop_unavailable"),
                                    Err(_) => {
                                        self.arbiter.help_timed_out();
                                        RemoteReply::Human {
                                            result: HumanResult::Timeout,
                                            note: None,
                                        }
                                    }
                                },
                            }
                        }
                    }
                }
                Ok(RemoteCommand::Hello) => RemoteReply::Hello {
                    kind: if scope == Scope::Human {
                        PeerKind::Human
                    } else {
                        PeerKind::Agent
                    },
                    scope,
                    control: Some(self.arbiter.control()),
                },
                Ok(command) if valid_remote_command(&command) => 'run: {
                    let agent = scope != Scope::Human;
                    if agent
                        && command.is_agent_input()
                        && let Err(code) = self.arbiter.agent_input()
                    {
                        break 'run RemoteReply::error(code);
                    }
                    if !agent && command.is_human_input() {
                        self.arbiter.human_input();
                    }
                    let Some(app) = &self.app_desktop else {
                        // Without the app there is no policy check, so agents may not send input.
                        if agent && command.is_agent_input() {
                            break 'run RemoteReply::error("desktop_unavailable");
                        }
                        break 'run tokio::task::spawn_blocking(move || execute(command))
                            .await
                            .unwrap_or_else(|_| RemoteReply::error("desktop_unavailable"));
                    };
                    // A person's pointer connection keeps button and drag order. An agent sends each
                    // gesture complete in one request, so it does not take the per-connection lock.
                    if !agent
                        && matches!(command, RemoteCommand::Pointer { .. })
                        && pointer.is_none()
                    {
                        *pointer = self.pointer.try_lock().ok();
                        if pointer.is_none() {
                            break 'run RemoteReply::error("pointer_busy");
                        }
                    }
                    let mut reply = tokio::select! {
                        biased;
                        _ = revoked(&authorization, peer, scope) => {
                            connection.close(1u32.into(), b"peer not authorized");
                            return Ok(());
                        }
                        reply = async {
                            if agent && command.is_agent_input() {
                                self.run_agent_input(app, command).await
                            } else {
                                (app.run(command).await, false)
                            }
                        } => {
                            approved = reply.1;
                            reply.0
                        }
                    };
                    if let RemoteReply::Displays { control, .. } = &mut reply {
                        *control = Some(self.arbiter.control());
                    }
                    reply
                }
                _ => RemoteReply::error("invalid_command"),
            };
            if let (Some(audit), Some(command)) = (&self.audit, &audited) {
                audit.record(peer, command, &reply, approved);
            }
            send.write_all(&serde_json::to_vec(&reply).map_err(AcceptError::from_err)?)
                .await
                .map_err(AcceptError::from_err)?;
            send.finish()?;
        }
        Ok(())
    }

    /// Runs an agent's input through the app's policy. A risky input waits for the person at the
    /// host, then runs once more marked as approved. Returns whether a person approved it.
    async fn run_agent_input(
        &self,
        app: &AppDesktop,
        command: RemoteCommand,
    ) -> (RemoteReply, bool) {
        let reply = app.request(command.clone(), None, Origin::Agent).await;
        let RemoteReply::ApprovalRequired { reason } = reply else {
            return (reply, false);
        };
        let decision = match self.arbiter.request_approval() {
            Ok(decision) => decision,
            Err(code) => return (RemoteReply::error(code), false),
        };
        println!(
            "Agent approval: {}",
            serde_json::json!({ "reason": reason })
        );
        match tokio::time::timeout(APPROVAL_TIMEOUT, decision).await {
            Ok(Ok(true)) => (
                app.request(command, None, Origin::ApprovedAgent).await,
                true,
            ),
            Ok(_) => (RemoteReply::error("approval_declined"), false),
            Err(_) => {
                self.arbiter.approval_timed_out();
                (RemoteReply::error("approval_timeout"), false)
            }
        }
    }

    #[cfg(any(unix, windows))]
    async fn serve_media(
        command: RemoteCommand,
        app: Option<AppDesktop>,
        peer: EndpointId,
        slot: Arc<MediaSlot>,
        send: &mut SendStream,
        connection: &Connection,
        feedback: Option<(Vec<u8>, RecvStream)>,
    ) -> Result<(), AcceptError> {
        if !valid_remote_command(&command) {
            return send_video_error(send, "invalid_command").await;
        }
        let Some(app) = app else {
            return send_video_error(send, "desktop_unavailable").await;
        };
        let is_audio = matches!(command, RemoteCommand::Audio { .. });
        let datagrams = matches!(
            command,
            RemoteCommand::Audio {
                datagrams: true,
                ..
            }
        ) && connection.max_datagram_size().is_some();
        let busy = if is_audio { "audio_busy" } else { "video_busy" };
        // The same controller switching display or settings ends its old stream at once.
        let Some((_active, turn)) = slot.claim(peer).await else {
            return send_video_error(send, busy).await;
        };
        let mut channel =
            crate::media_channel::MediaChannel::bind(is_audio).map_err(AcceptError::from_err)?;
        if let RemoteReply::Error { code } = app
            .request(command, Some(channel.name.clone()), Origin::Person)
            .await
        {
            return send_video_error(send, &code).await;
        }
        let (mut frames, mut to_app) =
            tokio::time::timeout(Duration::from_secs(9), channel.accept())
                .await
                .map_err(AcceptError::from_err)?
                .map_err(AcceptError::from_err)?;
        // The relay keeps the socket's write half even after the controller stops sending
        // feedback, because closing it would tell the app to stop capturing.
        let relay = async {
            if let Some((body, recv)) = feedback {
                relay_feedback(std::io::Cursor::new(body).chain(recv), &mut to_app).await;
            }
            std::future::pending::<()>().await
        };
        let transmit = async {
            if datagrams {
                crate::audio::relay(&mut frames, send, connection).await
            } else {
                tokio::io::copy(&mut frames, send).await.map(|_| ())
            }
        };
        tokio::select! {
            result = transmit => result.map_err(AcceptError::from_err)?,
            () = relay => {}
            // Dropping the socket tells the app to stop capturing.
            () = turn.stop.notified() => {}
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    async fn serve_media(
        _command: RemoteCommand,
        _app: Option<AppDesktop>,
        _peer: EndpointId,
        send: &mut SendStream,
        _connection: &Connection,
        _feedback: Option<(Vec<u8>, RecvStream)>,
    ) -> Result<(), AcceptError> {
        send_video_error(send, "desktop_unavailable").await
    }
}

/// Resolves once this peer no longer holds the session it connected with.
async fn revoked(authorization: &watch::Receiver<Sessions>, peer: EndpointId, scope: Scope) {
    let _ = authorization
        .clone()
        .wait_for(|sessions| sessions.scope(peer) != Some(scope))
        .await;
}

impl RemoteHost {
    /// Asks the app to press Copy, then streams a manifest record and every file's bytes.
    async fn serve_pull(&self, transfer: String, send: &mut SendStream) -> Result<(), AcceptError> {
        let Some(app) = &self.app_desktop else {
            return send_clipboard_error(send, "desktop_unavailable").await;
        };
        let (text, paths) = match app.run(RemoteCommand::ClipboardRead { transfer }).await {
            RemoteReply::ClipboardItems { text, paths } => (text, paths),
            RemoteReply::Error { code } => return send_clipboard_error(send, &code).await,
            _ => return send_clipboard_error(send, "clipboard_failed").await,
        };
        let paths = paths.into_iter().map(PathBuf::from).collect();
        // The controller learns the outcome from the stream itself.
        let _ = send_items(send, text, paths).await?;
        Ok(())
    }

    /// Receives pasted files into a fresh folder from the app, then asks the app to paste them.
    async fn serve_push(
        &self,
        transfer: String,
        manifest: ClipboardManifest,
        body: Vec<u8>,
        recv: &mut RecvStream,
    ) -> RemoteReply {
        let Some(app) = &self.app_desktop else {
            return RemoteReply::error("desktop_unavailable");
        };
        let mut input = std::io::Cursor::new(body).chain(recv);
        let mut folder = None;
        let mut paths = Vec::new();
        if manifest.entries.is_empty() {
            let mut extra = [0; 1];
            if !matches!(input.read(&mut extra).await, Ok(0)) {
                return RemoteReply::error("clipboard_invalid");
            }
        } else {
            let target = match app
                .run(RemoteCommand::ClipboardTarget {
                    transfer: transfer.clone(),
                })
                .await
            {
                RemoteReply::ClipboardFolder { path } => PathBuf::from(path),
                RemoteReply::Error { code } => return RemoteReply::Error { code },
                _ => return RemoteReply::error("clipboard_failed"),
            };
            match clipboard::receive_files(&manifest.entries, &mut input, &target, |_| {}).await {
                Ok(top) => {
                    paths = top
                        .iter()
                        .map(|path| path.to_string_lossy().into_owned())
                        .collect()
                }
                Err(error) => {
                    let _ = tokio::fs::remove_dir_all(&target).await;
                    return RemoteReply::error(clipboard::error_code(&error));
                }
            }
            folder = Some(target);
        }
        let reply = app
            .run(RemoteCommand::ClipboardPublish {
                transfer,
                text: manifest.text,
                paths,
            })
            .await;
        if matches!(reply, RemoteReply::Error { .. })
            && let Some(folder) = folder
        {
            let _ = tokio::fs::remove_dir_all(folder).await;
        }
        reply
    }
}

/// Streams text or files to a controller: a manifest record, then every file's bytes. The inner
/// result says whether the controller got everything, with the error code it saw otherwise.
async fn send_items(
    send: &mut SendStream,
    text: Option<String>,
    paths: Vec<PathBuf>,
) -> Result<Result<(), String>, AcceptError> {
    let (entries, sources) =
        match tokio::task::spawn_blocking(move || clipboard::collect(&paths)).await {
            Ok(Ok(listed)) => listed,
            Ok(Err(error)) => {
                let code = clipboard::error_code(&error);
                send_clipboard_error(send, code).await?;
                return Ok(Err(code.to_owned()));
            }
            Err(_) => {
                send_clipboard_error(send, "clipboard_failed").await?;
                return Ok(Err("clipboard_failed".to_owned()));
            }
        };
    let manifest = ClipboardManifest { text, entries };
    if !manifest.valid() {
        send_clipboard_error(send, "clipboard_unsupported").await?;
        return Ok(Err("clipboard_unsupported".to_owned()));
    }
    let header = serde_json::to_vec(&manifest).map_err(AcceptError::from_err)?;
    clipboard::write_record(send, CLIPBOARD_MANIFEST, &header)
        .await
        .map_err(AcceptError::from_err)?;
    if let Err(error) = clipboard::send_files(&manifest.entries, &sources, send, |_| {}).await {
        // The receiver sees the reset and discards what it received.
        let _ = send.reset(1u32.into());
        return Ok(Err(clipboard::error_code(&error).to_owned()));
    }
    Ok(Ok(()))
}

/// Passes a controller's frame acknowledgements and key-frame requests to the app. Only
/// well-formed feedback records are passed on; the first malformed one ends the relay, which
/// leaves the video itself running.
async fn relay_feedback(mut input: impl AsyncRead + Unpin, output: &mut (impl AsyncWrite + Unpin)) {
    let mut record = [0u8; 9];
    loop {
        if input.read_exact(&mut record[..5]).await.is_err() {
            return;
        }
        let length = u32::from_be_bytes([record[0], record[1], record[2], record[3]]);
        if feedback_length(record[4]) != Some(length) {
            return;
        }
        let end = 4 + length as usize;
        if input.read_exact(&mut record[5..end]).await.is_err()
            || output.write_all(&record[..end]).await.is_err()
        {
            return;
        }
    }
}

/// Reads a request header up to its newline. Requests without a body end at the stream's end
/// instead, as every request did before clipboard streaming. Returns the header and any body
/// bytes that arrived with it.
async fn read_header(recv: &mut RecvStream) -> Result<(Vec<u8>, Vec<u8>), AcceptError> {
    let mut data = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    let mut scanned = 0;
    loop {
        if let Some(end) = data[scanned..].iter().position(|byte| *byte == b'\n') {
            let body = data.split_off(scanned + end + 1);
            data.pop();
            return Ok((data, body));
        }
        scanned = data.len();
        if data.len() > MAX_REMOTE_REQUEST {
            return Err(AcceptError::from_err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request header too large",
            )));
        }
        match recv.read(&mut chunk).await.map_err(AcceptError::from_err)? {
            Some(read) => data.extend_from_slice(&chunk[..read]),
            None => return Ok((data, Vec::new())),
        }
    }
}

async fn send_clipboard_error(send: &mut SendStream, code: &str) -> Result<(), AcceptError> {
    clipboard::write_record(send, CLIPBOARD_ERROR, code.as_bytes())
        .await
        .map_err(AcceptError::from_err)
}

async fn send_video_error(send: &mut SendStream, code: &str) -> Result<(), AcceptError> {
    let size = (code.len() as u32 + 1).to_be_bytes();
    send.write_all(&size).await.map_err(AcceptError::from_err)?;
    send.write_all(&[VIDEO_ERROR])
        .await
        .map_err(AcceptError::from_err)?;
    send.write_all(code.as_bytes())
        .await
        .map_err(AcceptError::from_err)
}

#[cfg(target_os = "macos")]
pub(crate) fn permission(kind: &str, request: bool) -> std::io::Result<bool> {
    let response = native(&[kind, if request { "request" } else { "check" }], None)?;
    match (response.status.success(), response.stdout.as_slice()) {
        (true, b"granted\n") => Ok(true),
        (true, b"required\n") => Ok(false),
        _ => Err(std::io::Error::other("could not check macOS permission")),
    }
}

#[cfg(target_os = "macos")]
fn execute(command: RemoteCommand) -> RemoteReply {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let screenshot = matches!(command, RemoteCommand::Screenshot);
    let result = match command {
        RemoteCommand::Disconnect
        | RemoteCommand::Hello
        | RemoteCommand::ReleaseControl
        | RemoteCommand::OutboxWait
        | RemoteCommand::OutboxPull { .. }
        | RemoteCommand::RequestHuman { .. } => {
            unreachable!("session commands are handled by the host")
        }
        RemoteCommand::Screenshot => native(&["screenshot"], None),
        RemoteCommand::Wallpaper
        | RemoteCommand::AudioVolume { .. }
        | RemoteCommand::Capture { .. }
        | RemoteCommand::UiTree { .. }
        | RemoteCommand::Displays
        | RemoteCommand::ClipboardPull { .. }
        | RemoteCommand::ClipboardPush { .. }
        | RemoteCommand::ClipboardRead { .. }
        | RemoteCommand::ClipboardTarget { .. }
        | RemoteCommand::ClipboardPublish { .. }
        | RemoteCommand::Pointer { .. }
        | RemoteCommand::Audio { .. }
        | RemoteCommand::Video { .. } => {
            return RemoteReply::error("desktop_unavailable");
        }
        RemoteCommand::Click { x, y } => native(&["click", &x.to_string(), &y.to_string()], None),
        RemoteCommand::Key { key } => native(&["key", key.as_str()], None),
        RemoteCommand::Text { text } => native(&["text"], Some(text.as_bytes())),
    };
    match result {
        Ok(result)
            if result.status.success()
                && screenshot
                && result.stdout.starts_with(b"\x89PNG\r\n\x1a\n") =>
        {
            RemoteReply::Frame {
                png: STANDARD.encode(result.stdout),
            }
        }
        Ok(result) if result.status.success() && !screenshot => RemoteReply::Ok,
        Ok(result) => {
            let error = String::from_utf8_lossy(&result.stderr);
            if error
                .lines()
                .any(|line| line == "screen_permission_required")
            {
                RemoteReply::error("screen_permission_required")
            } else if error
                .lines()
                .any(|line| line == "input_permission_required")
            {
                RemoteReply::error("input_permission_required")
            } else {
                RemoteReply::error(if screenshot {
                    "capture_failed"
                } else {
                    "input_failed"
                })
            }
        }
        Err(_) => RemoteReply::error("desktop_unavailable"),
    }
}

#[cfg(not(target_os = "macos"))]
fn execute(_command: RemoteCommand) -> RemoteReply {
    RemoteReply::error("desktop_unavailable")
}

#[cfg(target_os = "macos")]
fn native(arguments: &[&str], input: Option<&[u8]>) -> std::io::Result<std::process::Output> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let executable = std::env::current_exe()?.with_file_name("koko-desktop");
    let mut command = Command::new(executable);
    command.args(arguments);
    if let Some(input) = input {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let write_result = child.stdin.take().unwrap().write_all(input);
        let output = child.wait_with_output()?;
        if output.status.success() {
            write_result?;
        }
        Ok(output)
    } else {
        command.stdin(Stdio::null()).output()
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use iroh::{EndpointAddr, SecretKey, protocol::Router};
    use koko_p2p::{
        bind_host,
        remote::{RemoteClient, send_command},
    };
    use koko_proto::{ControlState, MouseButton, PointerEvent};

    use super::*;

    #[tokio::test]
    async fn forwards_only_authorized_screenshots_to_the_app() -> Result<(), Box<dyn Error>> {
        let endpoint = bind_host(SecretKey::generate(), "127.0.0.1:0".parse()?).await?;
        let host = EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0]);
        let controller = SecretKey::generate();
        let (sessions, _) = watch::channel(Sessions::human(controller.public()));
        let (app_desktop, mut requests) = AppDesktop::channel();
        let router = Router::builder(endpoint)
            .accept(
                koko_proto::REMOTE_ALPN,
                RemoteHost {
                    sessions,
                    app_desktop: Some(app_desktop),
                    arbiter: Arc::new(Arbiter::new(Duration::ZERO, Duration::from_secs(60))),
                    audit: None,
                    outbox: Default::default(),
                    pointer: Mutex::new(()),
                    #[cfg(any(unix, windows))]
                    video: Default::default(),
                    #[cfg(any(unix, windows))]
                    audio: Default::default(),
                },
            )
            .spawn();

        let denied = send_command(
            SecretKey::generate(),
            host.clone(),
            &RemoteCommand::Screenshot,
        )
        .await
        .expect_err("unpaired requests must be rejected");
        assert!(format!("{denied:?}").contains("peer not authorized"));
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        let respond = async {
            let mut app = AppDesktopRequests::default();
            app.request(requests.recv().await.unwrap());
            app.reply(r#"0 {"status":"error","code":"capture_failed"}"#);
            app.reply(r#"1 {"status":"error","code":"screen_permission_required"}"#);
        };
        let (reply, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                send_command(controller, host, &RemoteCommand::Screenshot),
                respond
            )
        })
        .await?;
        assert!(
            matches!(reply?, RemoteReply::Error { code } if code == "screen_permission_required")
        );
        router.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn an_observer_agent_can_look_but_not_touch() -> Result<(), Box<dyn Error>> {
        let endpoint = bind_host(SecretKey::generate(), "127.0.0.1:0".parse()?).await?;
        let host = EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0]);
        let person = SecretKey::generate();
        let agent = SecretKey::generate();
        let (sessions, _) = watch::channel(Sessions {
            human: Some(person.public()),
            agent: Some((agent.public(), Scope::Observer)),
            ..Sessions::default()
        });
        let (app_desktop, mut requests) = AppDesktop::channel();
        let router = Router::builder(endpoint)
            .accept(
                koko_proto::REMOTE_ALPN,
                RemoteHost {
                    sessions: sessions.clone(),
                    app_desktop: Some(app_desktop),
                    arbiter: Arc::new(Arbiter::new(Duration::ZERO, Duration::from_secs(60))),
                    audit: None,
                    outbox: Default::default(),
                    pointer: Mutex::new(()),
                    #[cfg(any(unix, windows))]
                    video: Default::default(),
                    #[cfg(any(unix, windows))]
                    audio: Default::default(),
                },
            )
            .spawn();
        let client = RemoteClient::connect(agent.clone(), host.clone()).await?;
        let person_client = RemoteClient::connect(person, host).await?;

        let hello = client.send(&RemoteCommand::Hello).await?;
        assert!(matches!(
            hello,
            RemoteReply::Hello {
                kind: PeerKind::Agent,
                scope: Scope::Observer,
                ..
            }
        ));
        let pointer = client
            .send(&RemoteCommand::Pointer {
                display: 1,
                events: vec![PointerEvent::Move { x: 1, y: 1 }],
                source_os: None,
            })
            .await?;
        assert!(matches!(pointer, RemoteReply::Error { code } if code == "scope_denied"));
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        let capture = RemoteCommand::Capture {
            display: 1,
            edge: 1280,
            quality: 80,
            format: Some(koko_proto::ImageFormat::Png),
            cursor: Some(true),
        };
        let respond = async {
            let request = requests.recv().await.unwrap();
            assert!(matches!(
                request.command,
                RemoteCommand::Capture {
                    format: Some(koko_proto::ImageFormat::Png),
                    ..
                }
            ));
            request.reply.send(RemoteReply::Ok).unwrap();
        };
        let (reply, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(client.send(&capture), respond)
        })
        .await?;
        assert!(matches!(reply?, RemoteReply::Ok));

        // Ending the agent's session leaves the person's session in place.
        assert!(matches!(
            client.send(&RemoteCommand::Disconnect).await?,
            RemoteReply::Ok
        ));
        assert_eq!(sessions.borrow().agent, None);
        assert!(client.send(&RemoteCommand::Hello).await.is_err());
        assert!(matches!(
            person_client.send(&RemoteCommand::Hello).await?,
            RemoteReply::Hello {
                scope: Scope::Human,
                ..
            }
        ));
        client.close().await;
        person_client.close().await;
        router.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn clipboard_files_stream_in_both_directions() -> Result<(), Box<dyn Error>> {
        use koko_p2p::clipboard::{pull, push};

        const SIZE: usize = 128 * 1024 * 1024;
        let endpoint = bind_host(SecretKey::generate(), "127.0.0.1:0".parse()?).await?;
        let host = EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0]);
        let person = SecretKey::generate();
        let (sessions, _) = watch::channel(Sessions::human(person.public()));
        let (app_desktop, mut requests) = AppDesktop::channel();
        let router = Router::builder(endpoint)
            .accept(
                koko_proto::REMOTE_ALPN,
                RemoteHost {
                    sessions,
                    app_desktop: Some(app_desktop),
                    arbiter: Arc::new(Arbiter::new(Duration::ZERO, Duration::from_secs(60))),
                    audit: None,
                    outbox: Default::default(),
                    pointer: Mutex::new(()),
                    #[cfg(any(unix, windows))]
                    video: Default::default(),
                    #[cfg(any(unix, windows))]
                    audio: Default::default(),
                },
            )
            .spawn();

        // The host app copied a folder; the controller pastes a large file.
        let host_files = tempfile::tempdir()?;
        let folder = host_files.path().join("Project");
        std::fs::create_dir_all(folder.join("src"))?;
        std::fs::write(
            folder.join("src/big.bin"),
            (0..SIZE).map(|i| (i % 251) as u8).collect::<Vec<_>>(),
        )?;
        let pasted = tempfile::tempdir()?;
        let controller_files = tempfile::tempdir()?;
        let upload = controller_files.path().join("upload.bin");
        std::fs::write(&upload, vec![42; SIZE])?;

        let app_folder = folder.clone();
        let paste_target = pasted.path().join("KoKo-paste");
        let pasted_upload = paste_target.join("upload.bin");
        let app = tokio::spawn(async move {
            let mut published = Vec::new();
            while let Some(request) = requests.recv().await {
                let reply = match request.command {
                    RemoteCommand::ClipboardRead { .. } => RemoteReply::ClipboardItems {
                        text: None,
                        paths: vec![app_folder.to_string_lossy().into_owned()],
                    },
                    RemoteCommand::ClipboardTarget { .. } => {
                        std::fs::create_dir(&paste_target).unwrap();
                        RemoteReply::ClipboardFolder {
                            path: paste_target.to_string_lossy().into_owned(),
                        }
                    }
                    RemoteCommand::ClipboardPublish { paths, .. } => {
                        published = paths;
                        RemoteReply::Ok
                    }
                    other => panic!("unexpected {other:?}"),
                };
                request.reply.send(reply).unwrap();
            }
            published
        });

        let client = RemoteClient::connect(person, host).await?;
        let transfer = "01234567-89ab-cdef-0123-456789abcdef";
        let received_dir = tempfile::tempdir()?;
        let started = std::time::Instant::now();
        let command = RemoteCommand::ClipboardPull {
            transfer: transfer.into(),
        };
        let received = pull(&client, &command, received_dir.path(), |_, _| {}).await?;
        let pull_rate = SIZE as f64 / started.elapsed().as_secs_f64() / 1e6;
        assert_eq!(received.paths, [received_dir.path().join("Project")]);
        assert_eq!(
            std::fs::read(received_dir.path().join("Project/src/big.bin"))?,
            std::fs::read(folder.join("src/big.bin"))?
        );

        let started = std::time::Instant::now();
        push(&client, transfer, None, vec![upload], |_, _| {}).await?;
        let push_rate = SIZE as f64 / started.elapsed().as_secs_f64() / 1e6;
        assert_eq!(std::fs::read(&pasted_upload)?.len(), SIZE);
        eprintln!("loopback clipboard: pull {pull_rate:.0} MB/s, push {push_rate:.0} MB/s");

        client.close().await;
        router.shutdown().await?;
        let published = app.await?;
        assert_eq!(published, [pasted_upload.to_string_lossy().into_owned()]);
        Ok(())
    }

    #[tokio::test]
    async fn the_host_offers_files_to_a_waiting_controller() -> Result<(), Box<dyn Error>> {
        use koko_p2p::clipboard::pull;

        let endpoint = bind_host(SecretKey::generate(), "127.0.0.1:0".parse()?).await?;
        let host = EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0]);
        let person = SecretKey::generate();
        let (sessions, _) = watch::channel(Sessions::human(person.public()));
        let outbox = Arc::new(Outbox::default());
        let router = Router::builder(endpoint)
            .accept(
                koko_proto::REMOTE_ALPN,
                RemoteHost {
                    sessions,
                    app_desktop: Some(AppDesktop::channel().0),
                    arbiter: Arc::new(Arbiter::new(Duration::ZERO, Duration::from_secs(60))),
                    audit: None,
                    outbox: outbox.clone(),
                    pointer: Mutex::new(()),
                    #[cfg(any(unix, windows))]
                    video: Default::default(),
                    #[cfg(any(unix, windows))]
                    audio: Default::default(),
                },
            )
            .spawn();
        let files = tempfile::tempdir()?;
        let report = files.path().join("Report.pdf");
        std::fs::write(&report, b"quarterly")?;
        let client = RemoteClient::connect(person, host).await?;

        let started = std::time::Instant::now();
        let drop_files = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            outbox.add(vec![report.clone()])
        };
        let (offers, id) = tokio::join!(client.send(&RemoteCommand::OutboxWait), drop_files);
        let RemoteReply::Outbox { offers } = offers? else {
            panic!("expected offers");
        };
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait ends as soon as files arrive"
        );
        assert_eq!(offers[0].id, id);
        assert_eq!(offers[0].names, ["Report.pdf"]);

        let received_dir = tempfile::tempdir()?;
        let request = RemoteCommand::OutboxPull { offer: id.clone() };
        let received = pull(&client, &request, received_dir.path(), |_, _| {}).await?;
        assert_eq!(std::fs::read(&received.paths[0])?, b"quarterly");
        let again = tempfile::tempdir()?;
        let gone = pull(&client, &request, again.path(), |_, _| {}).await;
        assert_eq!(gone.err().as_deref(), Some("outbox_gone"));

        client.close().await;
        router.shutdown().await?;
        Ok(())
    }

    #[cfg(any(unix, windows))]
    async fn connect_media_app(
        requests: &mut mpsc::Receiver<DesktopRequest>,
        response: &mut RecvStream,
    ) -> Result<impl AsyncRead + AsyncWrite + Unpin + use<>, Box<dyn Error>> {
        let request = tokio::select! {
            request = requests.recv() => request.expect("the desktop channel is open"),
            early = response.read_chunk(256) => {
                panic!("daemon ended the QUIC stream before requesting the desktop app: {early:?}");
            }
        };
        let name = request.video_socket.expect("media endpoint");
        #[cfg(unix)]
        let stream = {
            use std::os::unix::fs::PermissionsExt;
            let path = std::path::Path::new(&name);
            assert_eq!(
                path.parent().unwrap().metadata()?.permissions().mode() & 0o777,
                0o700
            );
            tokio::net::UnixStream::connect(path).await?
        };
        #[cfg(windows)]
        let stream = {
            assert!(name.starts_with(r"\\.\pipe\koko-video-"));
            tokio::net::windows::named_pipe::ClientOptions::new().open(name)?
        };
        request.reply.send(RemoteReply::Ok).unwrap();
        Ok(stream)
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn media_app_relays_video_feedback_and_independent_audio_over_quic()
    -> Result<(), Box<dyn Error>> {
        let endpoint = bind_host(SecretKey::generate(), "127.0.0.1:0".parse()?).await?;
        let host = EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0]);
        let person = SecretKey::generate();
        let (sessions, _) = watch::channel(Sessions::human(person.public()));
        let (app, mut requests) = AppDesktop::channel();
        let router = Router::builder(endpoint)
            .accept(
                koko_proto::REMOTE_ALPN,
                RemoteHost {
                    sessions,
                    app_desktop: Some(app),
                    arbiter: Arc::new(Arbiter::new(Duration::ZERO, Duration::from_secs(60))),
                    audit: None,
                    outbox: Default::default(),
                    pointer: Mutex::new(()),
                    #[cfg(any(unix, windows))]
                    video: Default::default(),
                    #[cfg(any(unix, windows))]
                    audio: Default::default(),
                },
            )
            .spawn();
        let client = RemoteClient::connect(person, host).await?;
        let video = RemoteCommand::Video {
            display: 1,
            edge: 1280,
            quality: 70,
            fps: 30,
            audio: false,
            hevc: false,
            chroma444: false,
            feedback: true,
            cursor: None,
        };
        // Synthetic media records; their payloads are only used to check byte preservation.
        use koko_proto::{FEEDBACK_ACK, VIDEO_SEQUENCED_FRAME};
        const FRAME: [u8; 17] = [
            0,
            0,
            0,
            13,
            VIDEO_SEQUENCED_FRAME,
            0,
            0,
            0,
            42,
            1,
            0,
            0,
            0,
            3,
            0x65,
            255,
            10,
        ];
        let ack = [0, 0, 0, 5, FEEDBACK_ACK, 0, 0, 0, 42];
        let audio = [0, 0, 0, 7, 6, 0, 0, 0, 1, 255, 0];
        tokio::time::timeout(Duration::from_secs(15), async {
            let (mut feedback, mut frames) = client.open_stream(&video).await?;
            let mut capture = connect_media_app(&mut requests, &mut frames).await?;
            feedback.write_all(&ack).await?;
            feedback.finish()?;
            let mut received_ack = [0; 9];
            capture.read_exact(&mut received_ack).await?;
            assert_eq!(received_ack, ack);
            capture.write_all(&FRAME).await?;
            let mut received_frame = [0; FRAME.len()];
            frames.read_exact(&mut received_frame).await?;
            assert_eq!(received_frame, FRAME);

            let mut sound = client
                .open_command(&RemoteCommand::Audio {
                    timestamps: false,
                    feedback: false,
                    datagrams: false,
                })
                .await?;
            let mut audio_capture = connect_media_app(&mut requests, &mut sound).await?;
            let (_, mut replacement) = client.open_stream(&video).await?;
            let mut new_capture = connect_media_app(&mut requests, &mut replacement).await?;
            assert!(frames.read_to_end(64).await?.is_empty());
            new_capture.write_all(&FRAME).await?;
            drop(new_capture);
            assert_eq!(replacement.read_to_end(64).await?, FRAME);
            audio_capture.write_all(&audio).await?;
            drop(audio_capture);
            assert_eq!(sound.read_to_end(64).await?, audio);
            Ok::<_, Box<dyn Error>>(())
        })
        .await??;
        client.close().await;
        router.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn only_well_formed_feedback_reaches_the_app() {
        use koko_proto::{FEEDBACK_ACK, FEEDBACK_KEY_FRAME};
        let mut input = Vec::new();
        input.extend_from_slice(&5u32.to_be_bytes());
        input.push(FEEDBACK_ACK);
        input.extend_from_slice(&42u32.to_be_bytes());
        input.extend_from_slice(&1u32.to_be_bytes());
        input.push(FEEDBACK_KEY_FRAME);
        let valid = input.len();
        // An oversized ack ends the relay; nothing after it is passed on.
        input.extend_from_slice(&9u32.to_be_bytes());
        input.push(FEEDBACK_ACK);
        input.extend_from_slice(&[0; 8]);
        input.extend_from_slice(&1u32.to_be_bytes());
        input.push(FEEDBACK_KEY_FRAME);
        let mut output = Vec::new();
        relay_feedback(input.as_slice(), &mut output).await;
        assert_eq!(output, input[..valid]);
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn a_new_stream_from_the_same_controller_replaces_the_old_one() {
        let slot = MediaSlot::default();
        let person = SecretKey::generate().public();
        let agent = SecretKey::generate().public();

        let (active, turn) = slot.claim(person).await.expect("an idle slot is free");
        assert!(
            slot.claim(agent).await.is_none(),
            "another controller is refused"
        );

        let old_stream = async move {
            // Stands in for the copy loop of the stream being replaced.
            turn.stop.notified().await;
            drop((active, turn));
        };
        let (claimed, ()) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(slot.claim(person), old_stream)
        })
        .await
        .expect("the old stream ends at once instead of timing out");
        let (active, turn) = claimed.expect("the newer stream takes over");
        assert!(slot.current.lock().unwrap().is_some());
        drop((active, turn));
        assert!(slot.current.lock().unwrap().is_none());
        assert!(
            slot.claim(agent).await.is_some(),
            "a free slot serves anyone"
        );
    }

    #[tokio::test]
    async fn a_person_preempts_an_operating_agent() -> Result<(), Box<dyn Error>> {
        let endpoint = bind_host(SecretKey::generate(), "127.0.0.1:0".parse()?).await?;
        let host = EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0]);
        let person = SecretKey::generate();
        let agent = SecretKey::generate();
        let (sessions, _) = watch::channel(Sessions {
            human: Some(person.public()),
            agent: Some((agent.public(), Scope::AgentSafe)),
            ..Sessions::default()
        });
        let arbiter = Arc::new(Arbiter::new(Duration::ZERO, Duration::from_secs(60)));
        let (app_desktop, mut requests) = AppDesktop::channel();
        let router = Router::builder(endpoint)
            .accept(
                koko_proto::REMOTE_ALPN,
                RemoteHost {
                    sessions,
                    app_desktop: Some(app_desktop),
                    arbiter: arbiter.clone(),
                    audit: None,
                    outbox: Default::default(),
                    pointer: Mutex::new(()),
                    #[cfg(any(unix, windows))]
                    video: Default::default(),
                    #[cfg(any(unix, windows))]
                    audio: Default::default(),
                },
            )
            .spawn();
        let person_client = RemoteClient::connect(person, host.clone()).await?;
        let agent_client = RemoteClient::connect(agent, host).await?;
        let click = |x| RemoteCommand::Pointer {
            display: 1,
            events: vec![PointerEvent::Move { x, y: 10 }],
            source_os: None,
        };
        let answer = async |requests: &mut mpsc::Receiver<DesktopRequest>| {
            requests
                .recv()
                .await
                .unwrap()
                .reply
                .send(RemoteReply::Ok)
                .unwrap();
        };

        tokio::time::timeout(Duration::from_secs(10), async {
            // The person's pointer connection holds the pointer lock; the agent still gets through.
            let command = click(1);
            let (reply, ()) = tokio::join!(person_client.send(&command), answer(&mut requests));
            assert!(matches!(reply?, RemoteReply::Ok));
            let command = click(2);
            let (reply, ()) = tokio::join!(agent_client.send(&command), answer(&mut requests));
            assert!(matches!(reply?, RemoteReply::Ok));
            assert_eq!(arbiter.control(), ControlState::Active);

            let command = click(3);
            let (reply, ()) = tokio::join!(person_client.send(&command), answer(&mut requests));
            assert!(matches!(reply?, RemoteReply::Ok));
            assert_eq!(arbiter.control(), ControlState::Paused);
            let preempted = agent_client.send(&click(4)).await?;
            assert!(
                matches!(preempted, RemoteReply::Error { code } if code == "preempted_by_human")
            );
            assert!(matches!(
                requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            let hello = agent_client.send(&RemoteCommand::Hello).await?;
            assert!(matches!(
                hello,
                RemoteReply::Hello {
                    control: Some(ControlState::Paused),
                    ..
                }
            ));
            Ok::<_, Box<dyn Error>>(())
        })
        .await??;
        person_client.close().await;
        agent_client.close().await;
        router.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn an_agent_waits_for_a_person_to_answer() -> Result<(), Box<dyn Error>> {
        let endpoint = bind_host(SecretKey::generate(), "127.0.0.1:0".parse()?).await?;
        let host = EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0]);
        let agent = SecretKey::generate();
        let (sessions, _) = watch::channel(Sessions {
            human: None,
            agent: Some((agent.public(), Scope::AgentSafe)),
            ..Sessions::default()
        });
        let arbiter = Arc::new(Arbiter::new(Duration::ZERO, Duration::from_secs(60)));
        let router = Router::builder(endpoint)
            .accept(
                koko_proto::REMOTE_ALPN,
                RemoteHost {
                    sessions,
                    app_desktop: Some(AppDesktop::channel().0),
                    arbiter: arbiter.clone(),
                    audit: None,
                    outbox: Default::default(),
                    pointer: Mutex::new(()),
                    #[cfg(any(unix, windows))]
                    video: Default::default(),
                    #[cfg(any(unix, windows))]
                    audio: Default::default(),
                },
            )
            .spawn();
        let client = RemoteClient::connect(agent, host).await?;
        let request = RemoteCommand::RequestHuman {
            reason: "Please sign in to the bank website".into(),
            timeout_s: 30,
        };
        let person = async {
            while arbiter.control() != ControlState::AwaitingHuman {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            arbiter.answer(HumanResult::Resolved, Some("Done".into()));
        };
        let (reply, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(client.send(&request), person)
        })
        .await?;
        assert!(matches!(
            reply?,
            RemoteReply::Human { result: HumanResult::Resolved, note: Some(note) } if note == "Done"
        ));
        assert_eq!(arbiter.control(), ControlState::Active);
        client.close().await;
        router.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_risky_agent_input_runs_only_after_approval() -> Result<(), Box<dyn Error>> {
        let endpoint = bind_host(SecretKey::generate(), "127.0.0.1:0".parse()?).await?;
        let host = EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0]);
        let agent = SecretKey::generate();
        let (sessions, _) = watch::channel(Sessions {
            human: None,
            agent: Some((agent.public(), Scope::AgentSafe)),
            ..Sessions::default()
        });
        let arbiter = Arc::new(Arbiter::new(Duration::ZERO, Duration::from_secs(60)));
        let (app_desktop, mut requests) = AppDesktop::channel();
        let router = Router::builder(endpoint)
            .accept(
                koko_proto::REMOTE_ALPN,
                RemoteHost {
                    sessions,
                    app_desktop: Some(app_desktop),
                    arbiter: arbiter.clone(),
                    audit: None,
                    outbox: Default::default(),
                    pointer: Mutex::new(()),
                    #[cfg(any(unix, windows))]
                    video: Default::default(),
                    #[cfg(any(unix, windows))]
                    audio: Default::default(),
                },
            )
            .spawn();
        let client = RemoteClient::connect(agent.clone(), host.clone()).await?;
        let quit = RemoteCommand::Pointer {
            display: 1,
            events: vec![PointerEvent::KeyDown {
                code: 12,
                flags: 0x10,
                repeat: false,
            }],
            source_os: None,
        };

        for allow in [true, false] {
            let app = async {
                let first = requests.recv().await.unwrap();
                assert!(first.from == Origin::Agent);
                first
                    .reply
                    .send(RemoteReply::ApprovalRequired {
                        reason: "Press ⌘Q".into(),
                    })
                    .unwrap();
                while arbiter.control() != ControlState::AwaitingApproval {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                arbiter.decide(allow);
                if allow {
                    let second = requests.recv().await.unwrap();
                    assert!(second.from == Origin::ApprovedAgent);
                    second.reply.send(RemoteReply::Ok).unwrap();
                }
            };
            let (reply, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(client.send(&quit), app)
            })
            .await?;
            match (allow, reply?) {
                (true, RemoteReply::Ok) => {}
                (false, RemoteReply::Error { code }) if code == "approval_declined" => {}
                (_, other) => panic!("unexpected reply {other:?}"),
            }
            assert_eq!(arbiter.control(), ControlState::Active);
        }
        client.close().await;
        router.shutdown().await?;

        // Without the app nothing could check the policy, so agent input is refused.
        let endpoint = bind_host(SecretKey::generate(), "127.0.0.1:0".parse()?).await?;
        let host = EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0]);
        let (sessions, _) = watch::channel(Sessions {
            human: None,
            agent: Some((agent.public(), Scope::AgentSafe)),
            ..Sessions::default()
        });
        let router = Router::builder(endpoint)
            .accept(
                koko_proto::REMOTE_ALPN,
                RemoteHost {
                    sessions,
                    app_desktop: None,
                    arbiter: Arc::new(Arbiter::new(Duration::ZERO, Duration::from_secs(60))),
                    audit: None,
                    outbox: Default::default(),
                    pointer: Mutex::new(()),
                    #[cfg(any(unix, windows))]
                    video: Default::default(),
                    #[cfg(any(unix, windows))]
                    audio: Default::default(),
                },
            )
            .spawn();
        let reply = send_command(
            agent,
            host,
            &RemoteCommand::Text {
                text: "rm -rf ~\n".into(),
            },
        )
        .await?;
        assert!(matches!(reply, RemoteReply::Error { code } if code == "desktop_unavailable"));
        router.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_persistent_pointer_connection_preserves_button_order() -> Result<(), Box<dyn Error>>
    {
        let endpoint = bind_host(SecretKey::generate(), "127.0.0.1:0".parse()?).await?;
        let host = EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0]);
        let controller = SecretKey::generate();
        let (sessions, _) = watch::channel(Sessions::human(controller.public()));
        let (app_desktop, mut requests) = AppDesktop::channel();
        let router = Router::builder(endpoint)
            .accept(
                koko_proto::REMOTE_ALPN,
                RemoteHost {
                    sessions,
                    app_desktop: Some(app_desktop),
                    arbiter: Arc::new(Arbiter::new(Duration::ZERO, Duration::from_secs(60))),
                    audit: None,
                    outbox: Default::default(),
                    pointer: Mutex::new(()),
                    #[cfg(any(unix, windows))]
                    video: Default::default(),
                    #[cfg(any(unix, windows))]
                    audio: Default::default(),
                },
            )
            .spawn();
        let client = RemoteClient::connect(controller, host).await?;
        let respond = async {
            for kind in ["down", "move", "up"] {
                let request = requests.recv().await.unwrap();
                let RemoteCommand::Pointer {
                    display, events, ..
                } = request.command
                else {
                    panic!("expected a pointer request");
                };
                assert_eq!(display, 2);
                assert_eq!(serde_json::to_value(events).unwrap()[0]["kind"], kind);
                request.reply.send(RemoteReply::Ok).unwrap();
            }
        };
        let send = async {
            for event in [
                PointerEvent::Down {
                    x: 100,
                    y: 200,
                    button: MouseButton::Left,
                    clicks: 2,
                },
                PointerEvent::Move { x: 200, y: 250 },
                PointerEvent::Up {
                    x: 200,
                    y: 250,
                    button: MouseButton::Left,
                },
            ] {
                let reply = client
                    .send(&RemoteCommand::Pointer {
                        display: 2,
                        events: vec![event],
                        source_os: None,
                    })
                    .await?;
                assert!(matches!(reply, RemoteReply::Ok));
            }
            Ok::<_, Box<dyn Error>>(())
        };
        let (reply, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(send, respond)
        })
        .await?;
        reply?;
        client.close().await;
        router.shutdown().await?;
        Ok(())
    }
}
