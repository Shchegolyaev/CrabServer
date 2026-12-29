//! Each VOD request can start a fresh mpegtsmux. It starts each PID at 1,
//! so finish every segment at 0 (modulo 16), regardless of request order.
//! Repeat complete program tables and split PES payloads without changing
//! their contents. At most 15 extra packets per PID, no previous segment
//! required and no discontinuity or decoder reset at every HLS boundary.

use super::Part;
use anyhow::{Result, ensure};
use axum::body::Bytes;
use std::io::{Read, Seek, SeekFrom, Write};
use tempfile::NamedTempFile;

const PACKET: usize = 188;
const BLOCK: usize = 256 * PACKET;
const MAX_SEGMENT: u64 = 64 * 1024 * 1024;
const STREAMS: usize = 4;
type Packet = [u8; PACKET];

// One program with the two pads assigned by the worker.
fn stream_index(packet: &Packet) -> Result<Option<usize>> {
    ensure!(packet[0] == 0x47, "invalid MPEG-TS output");
    let pid = u16::from_be_bytes([packet[1] & 0x1f, packet[2]]);
    Ok(match pid {
        0 => Some(0),   // PAT
        32 => Some(1),  // PMT
        256 => Some(2), // H.264
        257 => Some(3), // AAC
        _ => None,
    })
}

fn advance_counter(packet: &mut Packet, increment: u8) {
    packet[3] = (packet[3] & 0xf0) | (packet[3].wrapping_add(increment) & 0x0f);
}

// Keep the original flags, PCR and PES start in the first packet. Each
// continuation carries one byte with the rest filled by adaptation stuffing.
fn split(packet: &mut Packet, count: u8) -> Result<Vec<Packet>> {
    let start = if packet[3] & 0x20 != 0 {
        5 + usize::from(packet[4])
    } else {
        4
    };
    ensure!(start < PACKET, "invalid MPEG-TS adaptation field");
    let keep = if packet[1] & 0x40 != 0 {
        // A segment can contain just one silent AAC frame. In that case
        // even optional PES fields may span packets. Keep the start code,
        // stream ID and length together, and preserve the entire byte stream.
        ensure!(start + 6 <= PACKET, "truncated PES header");
        6
    } else {
        1
    };
    let n = usize::from(count).min(PACKET.saturating_sub(start + keep));
    // If this packet was too short, insert the rest into an earlier one.
    advance_counter(packet, count - n as u8);
    let mut extra = Vec::with_capacity(n);
    for &byte in &packet[PACKET - n..] {
        let mut next = [0xff; PACKET];
        next[..6].copy_from_slice(&[
            0x47,
            packet[1] & 0x1f,
            packet[2],
            0x30 | (packet[3] & 15),
            182,
            0,
        ]);
        advance_counter(&mut next, extra.len() as u8 + 1);
        next[PACKET - 1] = byte;
        extra.push(next);
    }
    if n > 0 {
        packet.copy_within(start..PACKET - n, start + n);
        packet[3] |= 0x20;
        packet[4] = (start + n - 5) as u8;
        if start <= 5 && start + n > 5 {
            packet[5] = 0;
        }
        if start + n > 6 {
            packet[start.max(6)..start + n].fill(0xff);
        }
    }
    Ok(extra)
}

fn read_block(file: &mut NamedTempFile, block: &mut Vec<u8>, end: u64) -> Result<u64> {
    let start = end.saturating_sub(BLOCK as u64);
    file.seek(SeekFrom::Start(start))?;
    block.resize((end - start) as usize, 0);
    file.read_exact(block)?;
    Ok(start)
}

fn extra_packets(packet: &mut Packet, index: usize, count: u8) -> Result<Vec<Packet>> {
    if packet[3] & 0x10 == 0 {
        // Adaptation-only packets repeat the previous payload counter.
        advance_counter(packet, count);
        return Ok(Vec::new());
    }
    if index >= 2 {
        return split(packet, count);
    }
    // With just two elementary streams each program table fits in one packet.
    ensure!(packet[1] & 0x40 != 0, "incomplete program table");
    let mut copies = vec![*packet; usize::from(count)];
    for (i, copy) in copies.iter_mut().enumerate() {
        advance_counter(copy, i as u8 + 1);
    }
    Ok(copies)
}

fn align(file: &mut NamedTempFile, size: u64, has_audio: bool) -> Result<u64> {
    // Look up each final counter from the end. Normally a single block
    // contains all four, but one track may end well before the other.
    let mut block = Vec::with_capacity(BLOCK + STREAMS * 15 * PACKET);
    if size > BLOCK as u64 {
        read_block(file, &mut block, BLOCK as u64)?;
        ensure!(
            block.chunks_exact(PACKET).all(|p| p[0] == 0x47),
            "invalid MPEG-TS header"
        );
    }
    let tracks = if has_audio { STREAMS } else { STREAMS - 1 };
    let mut last = [None; STREAMS];
    let mut end = size;
    while end > 0 {
        end = read_block(file, &mut block, end)?;
        for packet in block.as_chunks::<PACKET>().0.iter().rev() {
            if let Some(index) = stream_index(packet)? {
                last[index].get_or_insert(packet[3] & 15);
            }
        }
        if last[..tracks].iter().all(Option::is_some) {
            break;
        }
    }
    let mut remaining = last.map(|cc| (16 - cc.unwrap_or(0)) & 15);
    let added = remaining.iter().copied().sum::<u8>();
    let output_size = size + u64::from(added) * PACKET as u64;
    ensure!(output_size <= MAX_SEGMENT, "MPEG-TS segment too large");

    // Expand only the affected suffix, backwards, so we never overwrite
    // unread data or hold a second copy of a multi-megabyte segment.
    end = size;
    let mut dest = output_size;
    while dest > end {
        ensure!(end > 0, "insufficient MPEG-TS payload");
        end = read_block(file, &mut block, end)?;
        for offset in (0..block.len()).step_by(PACKET).rev() {
            let packet: &mut Packet = (&mut block[offset..offset + PACKET]).try_into()?;
            let Some(index) = stream_index(packet)? else {
                continue;
            };
            let count = remaining[index];
            if count == 0 {
                continue;
            }
            let extra = extra_packets(packet, index, count)?;
            remaining[index] -= extra.len() as u8;
            let at = offset + PACKET;
            block.splice(at..at, extra.as_flattened().iter().copied());
        }
        dest -= block.len() as u64;
        file.seek(SeekFrom::Start(dest))?;
        file.write_all(&block)?;
    }
    Ok(output_size)
}

impl Part {
    pub(in crate::http::hls) fn transport_stream(
        mut file: NamedTempFile,
        number: u32,
        has_audio: bool,
    ) -> Result<Self> {
        let size = file.as_file().metadata()?.len();
        ensure!(
            (PACKET as u64..=MAX_SEGMENT).contains(&size) && size.is_multiple_of(PACKET as u64),
            "unexpected segment size"
        );
        let size = align(&mut file, size, has_audio)?;
        Ok(Self {
            number,
            file,
            init: Bytes::new(),
            size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(packet: &Packet) -> &[u8] {
        let start = if packet[3] & 0x20 == 0 {
            4
        } else {
            5 + usize::from(packet[4])
        };
        &packet[start..]
    }

    #[test]
    fn splitting_preserves_payload_flags_and_pcr() -> Result<()> {
        for start in [4, 5, 6, 12, 160, 185, 187] {
            for count in 1..16 {
                let mut packet = std::array::from_fn(|i| i as u8);
                packet[..4].copy_from_slice(&[0x47, 1, 0, 0x11]);
                if start > 4 {
                    packet[3] |= 0x20;
                    packet[4] = (start - 5) as u8;
                    if start >= 12 {
                        packet[5] = 0x10;
                    }
                }
                let original = packet;
                let extra = split(&mut packet, count)?;
                let mut bytes = payload(&packet).to_vec();
                for (i, next) in extra.iter().enumerate() {
                    assert_eq!(next[3] & 15, (packet[3] + i as u8 + 1) & 15);
                    assert_eq!(next[1] & 0x40, 0);
                    bytes.extend_from_slice(payload(next));
                }
                assert_eq!(bytes, payload(&original));
                if start >= 12 {
                    assert_eq!(packet[5..12], original[5..12]);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn a_single_silent_aac_frame_can_complete_the_counter_cycle() -> Result<()> {
        let mut packet = [0xff; PACKET];
        packet[..6].copy_from_slice(&[0x47, 0x41, 1, 0x31, 156, 0]);
        packet[161..].copy_from_slice(&[
            0, 0, 1, 0xc0, 0, 21, 0x81, 0x80, 5, 0x21, 0x4d, 0x65, 0xf7, 0x21, 0xff, 0xf1, 0x4e,
            0xb0, 1, 0xbf, 0xfc, 0x21, 0x10, 4, 0x60, 0x8c, 0x1c,
        ]);
        let original = packet;
        let extra = split(&mut packet, 15)?;
        assert_eq!(extra.len(), 15);
        assert_eq!(extra[14][3] & 15, 0);
        let mut bytes = payload(&packet).to_vec();
        for next in &extra {
            assert_eq!(next[1] & 0x40, 0);
            bytes.extend_from_slice(payload(next));
        }
        assert_eq!(bytes, payload(&original));
        Ok(())
    }

    #[test]
    fn short_final_packet_borrows_from_the_previous_block() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        let mut video = [0x55; PACKET];
        video[..4].copy_from_slice(&[0x47, 1, 0, 0x11]);
        file.write_all(&video)?;
        let mut tail = [0xff; PACKET];
        tail[..6].copy_from_slice(&[0x47, 1, 0, 0x32, 182, 0]);
        tail[PACKET - 1] = 0x77;
        file.write_all(&tail)?;
        let mut null = [0xff; PACKET];
        null[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
        for _ in 1..BLOCK / PACKET {
            file.write_all(&null)?;
        }
        let mut part = Part::transport_stream(file, 0, false)?;
        let mut data = Vec::new();
        part.file.rewind()?;
        part.file.read_to_end(&mut data)?;
        assert_eq!(part.size, data.len() as u64);
        let (packets, rest) = data.as_chunks::<PACKET>();
        assert!(rest.is_empty());
        assert!(packets[16..].iter().all(|p| *p == null));
        for (i, packet) in packets[..16].iter().enumerate() {
            assert_eq!(packet[3] & 15, (i as u8 + 1) & 15);
        }
        let bytes: Vec<u8> = packets[..16].iter().flat_map(payload).copied().collect();
        assert_eq!(bytes, [payload(&video), payload(&tail)].concat());
        Ok(())
    }
}
