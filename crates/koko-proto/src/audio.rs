//! The reliable audio stream carries formats and errors. Each datagram contains its format
//! generation and one or two access units, oldest first. A second copy repairs one lost datagram.
pub const MAGIC: &[u8; 3] = b"KA1";
pub const RELIABLE_PACKET: u8 = 12;
pub const MAX_RECORD: usize = 16_385;

pub fn unit(sequence: u32, pts_us: i64, aac: &[u8]) -> Vec<u8> {
    let mut unit = Vec::with_capacity(14 + aac.len());
    unit.extend_from_slice(&sequence.to_be_bytes());
    unit.extend_from_slice(&pts_us.to_be_bytes());
    unit.extend_from_slice(&(aac.len() as u16).to_be_bytes());
    unit.extend_from_slice(aac);
    unit
}

pub fn packet(generation: u32, previous: &[u8], current: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(7 + previous.len() + current.len());
    packet.extend_from_slice(MAGIC);
    packet.extend_from_slice(&generation.to_be_bytes());
    packet.extend_from_slice(previous);
    packet.extend_from_slice(current);
    packet
}

pub fn generation(packet: &[u8]) -> Option<(u32, &[u8])> {
    let rest = packet.strip_prefix(MAGIC)?;
    Some((
        u32::from_be_bytes(rest.get(..4)?.try_into().ok()?),
        &rest[4..],
    ))
}

pub fn take_unit<'a>(bytes: &mut &'a [u8]) -> Option<(u32, i64, &'a [u8])> {
    let header = bytes.get(..14)?;
    let seq = u32::from_be_bytes(header[..4].try_into().ok()?);
    let pts = i64::from_be_bytes(header[4..12].try_into().ok()?);
    let len = u16::from_be_bytes(header[12..14].try_into().ok()?) as usize;
    if len == 0 || len > MAX_RECORD - 5 {
        return None;
    }
    let data = bytes.get(14..14 + len)?;
    *bytes = &bytes[14 + len..];
    Some((seq, pts, data))
}
