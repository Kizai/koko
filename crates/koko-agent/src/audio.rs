use koko_p2p::remote::RemoteClient;
use koko_proto::{RemoteCommand, VIDEO_STREAM_INFO, audio};
use std::error::Error;
use std::io::{self, Write};
use std::time::Duration;
use tokio::sync::watch;

fn record(output: &mut impl Write, kind: u8, data: &[u8]) -> io::Result<()> {
    output.write_all(&((data.len() + 1) as u32).to_be_bytes())?;
    output.write_all(&[kind])?;
    output.write_all(data)
}

#[derive(Default)]
struct Playback {
    generation: u32,
    last: Option<u32>,
    last_clock: Option<i64>,
    feedback: bool,
    datagrams: bool,
}

impl Playback {
    fn packet(
        &mut self,
        packet: &[u8],
        from_datagram: bool,
        output: &mut impl Write,
        ack: &watch::Sender<[u8; 4]>,
    ) -> io::Result<()> {
        let Some((generation, mut units)) = audio::generation(packet) else {
            return Ok(());
        };
        if generation != self.generation || generation == 0 {
            return Ok(());
        }
        for _ in 0..2 {
            if units.is_empty() {
                break;
            }
            let Some((seq, pts, data)) = audio::take_unit(&mut units) else {
                break;
            };
            let distance = self.last.map(|last| seq.wrapping_sub(last));
            if distance.is_some_and(|n| n == 0 || n >= 1 << 31) {
                continue;
            }
            if from_datagram && !self.datagrams {
                record(output, VIDEO_STREAM_INFO, br#"{"audioDatagrams":true}"#)?;
                self.datagrams = true;
            }
            if pts >= 0
                && (distance != Some(1)
                    || self
                        .last_clock
                        .is_none_or(|p| pts < p || pts - p >= 250_000))
            {
                record(
                    output,
                    VIDEO_STREAM_INFO,
                    &serde_json::to_vec(&serde_json::json!({"audioPTSUs": pts}))?,
                )?;
                self.last_clock = Some(pts);
            }
            output.write_all(&((5 + data.len()) as u32).to_be_bytes())?;
            output.write_all(&[6])?;
            output.write_all(&seq.to_be_bytes())?;
            output.write_all(data)?;
            output.flush()?;
            self.last = Some(seq);
            if self.feedback {
                ack.send_replace(seq.to_be_bytes());
            }
        }
        Ok(())
    }
}

pub(super) async fn receive(client: &RemoteClient) -> Result<(), Box<dyn Error>> {
    let (mut send, mut recv) = client
        .open_stream(&RemoteCommand::Audio {
            timestamps: true,
            feedback: true,
            datagrams: true,
        })
        .await?;
    let (ack, mut latest) = tokio::sync::watch::channel([0u8; 4]);
    tokio::spawn(async move {
        while latest.changed().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let sequence = *latest.borrow_and_update();
            if send.write_all(&super::ack_record(&sequence)).await.is_err() {
                break;
            }
        }
    });
    let mut output = io::stdout().lock();
    let mut playback = Playback::default();
    // Hosts predating feedback require EOF after the request JSON. Retry only an
    // empty subscription, never a host error record or a stream already in use.
    let mut try_legacy = true;
    let mut bytes = vec![0; audio::MAX_RECORD + 32];
    loop {
        // Keep the in-progress ordered read alive across datagrams, even when only
        // half of a length prefix has arrived. Formats always win when both are ready.
        let size = {
            let incoming = async {
                let mut length = [0; 4];
                if recv.read(&mut length[..1]).await?.is_none() {
                    return Ok(None);
                }
                recv.read_exact(&mut length[1..]).await?;
                let size = u32::from_be_bytes(length) as usize;
                let body = bytes
                    .get_mut(..size)
                    .filter(|b| !b.is_empty())
                    .ok_or("invalid audio packet size")?;
                recv.read_exact(body).await?;
                Ok::<_, Box<dyn Error>>(Some(size))
            };
            tokio::pin!(incoming);
            loop {
                tokio::select! {
                    biased;
                    size = &mut incoming => break size?,
                    result = client.connection().read_datagram(), if playback.generation != 0 => {
                        playback.packet(&result?, true, &mut output, &ack)?;
                    }
                }
            }
        };
        let Some(size) = size else {
            if try_legacy {
                try_legacy = false;
                recv = client
                    .open_command(&RemoteCommand::Audio {
                        timestamps: false,
                        feedback: false,
                        datagrams: false,
                    })
                    .await?;
                continue;
            }
            break;
        };
        try_legacy = false;
        let body = &bytes[..size];
        match body[0] {
            audio::RELIABLE_PACKET => {
                playback.packet(&body[1..], false, &mut output, &ack)?;
                continue;
            }
            5 => {
                playback.generation = playback.generation.wrapping_add(1);
                playback.last = None;
                playback.last_clock = None;
            }
            VIDEO_STREAM_INFO if !playback.feedback => {
                let info: serde_json::Value = serde_json::from_slice(&body[1..])?;
                playback.feedback = info["audioFeedback"].as_bool() == Some(true);
            }
            6 if playback.feedback && size > 5 => {
                ack.send_replace(body[1..5].try_into()?);
            }
            _ => {}
        }
        record(&mut output, body[0], &body[1..])?;
        output.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_packet_recovered_once_and_late_frames_ignored_across_wrap() {
        let (tx, rx) = watch::channel([0; 4]);
        let mut player = Playback {
            generation: 1,
            feedback: true,
            ..Default::default()
        };
        let a = audio::unit(u32::MAX, -1, &[1]);
        let b = audio::unit(0, -1, &[2]);
        let mut output = Vec::new();
        player
            .packet(&audio::packet(1, &a, &b), true, &mut output, &tx)
            .unwrap();
        let length = output.len();
        assert!(length > 20 && output.ends_with(&[0, 0, 0, 6, 6, 0, 0, 0, 0, 2]));
        assert_eq!(player.last, Some(0));
        player
            .packet(&audio::packet(1, &[], &a), true, &mut output, &tx)
            .unwrap();
        player
            .packet(&audio::packet(2, &[], &b), true, &mut output, &tx)
            .unwrap();
        assert_eq!(output.len(), length);
        assert_eq!(*rx.borrow(), 0u32.to_be_bytes());
    }
}
