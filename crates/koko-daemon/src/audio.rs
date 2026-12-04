use iroh::endpoint::Connection;
use koko_proto::audio;
use std::{
    io,
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Called inside the authorized audio slot, under the same revocation and disconnect
/// select as reliable media. The format always reaches the viewer on the reliable stream.
pub(crate) async fn relay(
    input: &mut (impl AsyncRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
    conn: &Connection,
) -> io::Result<()> {
    let mut record = vec![0; audio::MAX_RECORD];
    let mut generation = 0u32;
    let mut previous = Vec::new();
    let mut frames = 0u32;
    let mut sample_rate = 48_000u32;
    let mut marker = None;
    let mut anchor = None;
    let mut checked = None::<Instant>;
    let mut redundant = true;
    let (mut sent, mut lost) = (0, 0);
    loop {
        let size = input.read_u32().await? as usize;
        let body = record
            .get_mut(..size)
            .filter(|b| !b.is_empty())
            .ok_or(io::ErrorKind::InvalidData)?;
        input.read_exact(body).await?;
        match body[0] {
            5 if body.len() > 15 => {
                // Format header: kind, format ID, sample rate, channels, frames per packet.
                sample_rate = u32::from_be_bytes(body[5..9].try_into().unwrap()).max(1);
                frames = u32::from_be_bytes(body[11..15].try_into().unwrap());
                generation = generation.wrapping_add(1);
                previous.clear();
                marker = None;
                anchor = None;
            }
            10 => {
                // A record that is not valid JSON is passed on; it must not end the audio.
                let info = serde_json::from_slice::<serde_json::Value>(&body[1..]).ok();
                if let Some(pts) = info.as_ref().and_then(|info| info["audioPTSUs"].as_i64()) {
                    marker = Some(pts);
                    continue;
                }
            }
            6 if body.len() > 5 && generation != 0 => {
                let seq = u32::from_be_bytes(body[1..5].try_into().unwrap());
                if let Some(pts) = marker.take() {
                    anchor = Some((seq, pts));
                }
                let pts = anchor
                    .and_then(|(base, time)| {
                        let n = u64::from(seq.wrapping_sub(base));
                        let delta = n.checked_mul(u64::from(frames))?.checked_mul(1_000_000)?
                            / u64::from(sample_rate);
                        time.checked_add(i64::try_from(delta).ok()?)
                    })
                    .unwrap_or(-1);
                let current = audio::unit(seq, pts, &body[5..]);
                if checked.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                    if let Some(path) = conn.paths().iter().find(|p| p.is_selected()) {
                        let stats = path.stats();
                        redundant = conn
                            .rtt(path.id())
                            .is_some_and(|rtt| rtt >= Duration::from_millis(25))
                            || (stats.sent_packets > sent && stats.lost_packets > lost);
                        (sent, lost) = (stats.sent_packets, stats.lost_packets);
                    }
                    checked = Some(Instant::now());
                }
                let mtu = conn.max_datagram_size().unwrap_or(0);
                let backup = if redundant && 7 + current.len() + previous.len() <= mtu {
                    &previous[..]
                } else {
                    &[]
                };
                let packet = audio::packet(generation, backup, &current);
                previous = current;
                if packet.len() <= mtu && conn.send_datagram(packet.into()).is_ok() {
                    continue;
                }
                // A large access unit or a path whose MTU just changed can arrive late.
                // The receiver applies the same sequence check to both carriers.
                let packet = audio::packet(generation, &[], &previous);
                output.write_u32((1 + packet.len()) as u32).await?;
                output.write_u8(audio::RELIABLE_PACKET).await?;
                output.write_all(&packet).await?;
                continue;
            }
            _ => {}
        }
        output.write_u32(size as u32).await?;
        output.write_all(body).await?;
    }
}
