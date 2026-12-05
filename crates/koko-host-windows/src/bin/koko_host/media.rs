//! One media subscription's pipe to koko-daemon: records go out, the controller's feedback
//! comes back on the same pipe. Video and audio each run their producer on their own thread.
use koko_proto::{
    FEEDBACK_ACK, FEEDBACK_KEY_FRAME, MAX_VIDEO_PACKET, VIDEO_ERROR, feedback_length,
};
use std::{
    error::Error,
    io,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::ClientOptions,
    sync::mpsc,
};

pub(super) struct Feedback {
    /// The daemon closed the pipe: the controller left or the subscription was replaced.
    pub closed: AtomicBool,
    pub key: AtomicBool,
    /// The newest acknowledgement not yet taken, and when it arrived.
    ack: Mutex<Option<(u32, Instant)>>,
}

impl Feedback {
    /// The newest sequence number the controller acknowledged since the last call, and when the
    /// acknowledgement arrived. It covers every earlier frame, so older ones add nothing.
    pub fn take_ack(&self) -> Option<(u32, Instant)> {
        self.ack
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

pub(super) type Records = mpsc::Sender<Vec<u8>>;

/// Connects to the daemon's pipe and runs `produce` on a thread named `name` until it returns
/// or the pipe closes. `queue` bounds how many records wait for the pipe. A failure that is not
/// a closed pipe ends the stream with an error record carrying `failure`.
pub(super) fn serve(
    pipe: &str,
    name: &str,
    queue: usize,
    failure: &'static str,
    produce: impl FnOnce(&Feedback, &Records) -> Result<(), Box<dyn Error>> + Send + 'static,
) -> io::Result<()> {
    let channel = ClientOptions::new().open(pipe)?;
    let (mut input, mut output) = tokio::io::split(channel);
    let (send, mut receive) = mpsc::channel::<Vec<u8>>(queue);
    let state = Arc::new(Feedback {
        closed: AtomicBool::new(false),
        key: AtomicBool::new(false),
        ack: Mutex::new(None),
    });
    let worker_state = state.clone();
    let label = name.to_owned();
    thread::Builder::new().name(name.into()).spawn(move || {
        if let Err(error) = produce(&worker_state, &send)
            && !worker_state.closed.load(Ordering::Relaxed)
        {
            eprintln!("{label} failed: {error}");
            let _ = record(&send, VIDEO_ERROR, failure.as_bytes());
        }
    })?;
    tokio::spawn(async move {
        let write = async {
            while let Some(packet) = receive.recv().await {
                if output.write_all(&packet).await.is_err() {
                    break;
                }
            }
        };
        tokio::select! { () = write => {}, () = read_feedback(&mut input, &state) => {} }
        state.closed.store(true, Ordering::Relaxed);
    });
    Ok(())
}

async fn read_feedback(input: &mut (impl AsyncRead + Unpin), state: &Feedback) {
    let mut header = [0; 5];
    while input.read_exact(&mut header).await.is_ok() {
        let length = u32::from_be_bytes(header[..4].try_into().unwrap());
        if feedback_length(header[4]) != Some(length) {
            break;
        }
        match header[4] {
            FEEDBACK_ACK => match input.read_u32().await {
                Ok(sequence) => {
                    *state.ack.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some((sequence, Instant::now()));
                }
                Err(_) => break,
            },
            FEEDBACK_KEY_FRAME => state.key.store(true, Ordering::Relaxed),
            _ => break,
        }
    }
}

/// Queues one record; false once the pipe is gone.
pub(super) fn record(send: &Records, kind: u8, payload: &[u8]) -> bool {
    let size = payload.len() + 1;
    if size > MAX_VIDEO_PACKET {
        return false;
    }
    let mut packet = Vec::with_capacity(4 + size);
    packet.extend_from_slice(&(size as u32).to_be_bytes());
    packet.push(kind);
    packet.extend_from_slice(payload);
    send.blocking_send(packet).is_ok()
}
