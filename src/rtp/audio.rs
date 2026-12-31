//! G.711 μ-law (`PCMU`) RTP packetizer (RFC 3550 + RFC 3551).
//!
//! Input is a stream of ITU-T G.711 μ-law octets at 8 kHz mono (one octet per sample).
//! [`PcmuPacketizer`] emits fixed-size RTP packets into a caller-owned [`PacketPool`] (default
//! `160` bytes = 20 ms per RFC 3551 section 4.5.14, configurable within `80..=1400` bytes),
//! advancing the 8 kHz RTP timestamp by the exact payload byte/sample count per packet, wrapping
//! 16-bit sequence numbers and 32-bit timestamps modulo 2^16 / 2^32, and setting the RTP marker
//! bit (`M = true`) on the first packet after start or [`PcmuPacketizer::reset`] (RFC 3551
//! section 4.1 talkspurt start) and `false` thereafter.
//!
//! Trailing bytes shorter than one packet are buffered in a pre-allocated carryover buffer and
//! bridged cleanly into the next call without extra copies or steady-state allocations.
//!
//! References:
//! - [RTP: A Transport Protocol for Real-Time Applications, RFC 3550](https://www.rfc-editor.org/rfc/rfc3550)
//! - [RTP Profile for Audio and Video Conferences with Minimal Control, RFC 3551](https://www.rfc-editor.org/rfc/rfc3551),
//!   section 4.1 (audio marker bit) and section 4.5.14 / Table 4 (`PCMU`, payload type `0`, 8 kHz)

use std::fmt;

use thiserror::Error;

use super::{ConfigError, HEADER_LEN, PacketPool, Stream, StreamConfig};

/// Static RTP payload type for ITU-T G.711 μ-law (`PCMU`, RFC 3551 Table 4).
pub const PAYLOAD_TYPE: u8 = 0;

/// RTP clock rate for `PCMU` in hertz (RFC 3551 Table 4).
pub const CLOCK_RATE_HZ: u32 = 8_000;

/// Default packetization payload size: 20 ms at 8 kHz (`160` bytes, RFC 3551 section 4.5.14).
pub const DEFAULT_PACKET_BYTES: usize = 160;

/// Minimum configurable packetization payload size: 10 ms at 8 kHz (`80` bytes).
pub const MIN_PACKET_BYTES: usize = 80;

/// Maximum configurable packetization payload size (`1_400` bytes).
pub const MAX_PACKET_BYTES: usize = 1_400;

/// Errors returned when configuring [`PcmuPacketizer`].
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum PcmuError {
    /// Invalid RTP stream configuration (payload type over 127 or MTU smaller than
    /// `HEADER_LEN + packet_bytes`).
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Configured packet payload size is outside `80..=1400` bytes.
    #[error("PCMU packet size {size} is outside {min}..={max} bytes")]
    InvalidPacketBytes {
        /// Requested packet payload size in bytes.
        size: usize,
        /// Minimum allowed packet payload size in bytes.
        min: usize,
        /// Maximum allowed packet payload size in bytes.
        max: usize,
    },
}

/// Packetizer turning G.711 μ-law (`PCMU`) byte streams into RFC 3551 RTP packets.
///
/// `Debug` omits buffered audio bytes, reporting `pending_bytes` instead.
#[derive(Clone)]
pub struct PcmuPacketizer {
    stream: Stream,
    packet_bytes: usize,
    packet_samples: u32,
    timestamp: u32,
    marker_next: bool,
    pending: Vec<u8>,
}

impl fmt::Debug for PcmuPacketizer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PcmuPacketizer")
            .field("stream", &self.stream)
            .field("packet_bytes", &self.packet_bytes)
            .field("packet_samples", &self.packet_samples)
            .field("timestamp", &self.timestamp)
            .field("marker_next", &self.marker_next)
            .field("pending_bytes", &self.pending.len())
            .finish()
    }
}

impl PcmuPacketizer {
    /// Create a packetizer with the RFC 3551 default 20 ms packet size (`160` bytes).
    ///
    /// Use [`PAYLOAD_TYPE`] (`0`) in `config.payload_type` unless negotiating another value.
    ///
    /// # Errors
    /// [`PcmuError::Config`] when `config.payload_type > 127` or `config.mtu < 172`
    /// (`HEADER_LEN + 160`).
    pub fn new(config: StreamConfig, initial_timestamp: u32) -> Result<Self, PcmuError> {
        Self::with_packet_bytes(config, initial_timestamp, DEFAULT_PACKET_BYTES)
    }

    /// Create a packetizer with a custom packet payload size within `80..=1400` bytes.
    ///
    /// # Errors
    /// - [`PcmuError::InvalidPacketBytes`] when `packet_bytes` is outside `80..=1400`
    /// - [`PcmuError::Config`] when `config.payload_type > 127` or
    ///   `config.mtu < HEADER_LEN + packet_bytes`
    pub fn with_packet_bytes(
        config: StreamConfig, initial_timestamp: u32, packet_bytes: usize,
    ) -> Result<Self, PcmuError> {
        if !(MIN_PACKET_BYTES..=MAX_PACKET_BYTES).contains(&packet_bytes) {
            return Err(PcmuError::InvalidPacketBytes {
                size: packet_bytes,
                min: MIN_PACKET_BYTES,
                max: MAX_PACKET_BYTES,
            });
        }
        let stream = Stream::new(config, HEADER_LEN + packet_bytes)?;
        let packet_samples = u32::try_from(packet_bytes).unwrap_or(0);
        Ok(Self {
            stream,
            packet_bytes,
            packet_samples,
            timestamp: initial_timestamp,
            marker_next: true,
            pending: Vec::with_capacity(packet_bytes),
        })
    }

    /// Configured payload size per emitted RTP packet, in bytes (and 8 kHz samples).
    #[must_use]
    pub fn packet_bytes(&self) -> usize {
        self.packet_bytes
    }

    /// Sequence number the next emitted RTP packet will carry.
    #[must_use]
    pub fn next_sequence(&self) -> u16 {
        self.stream.sequence()
    }

    /// RTP timestamp the next emitted RTP packet will carry.
    #[must_use]
    pub fn next_timestamp(&self) -> u32 {
        self.timestamp
    }

    /// Number of trailing μ-law bytes currently buffered awaiting completion of the next packet.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Reset carryover bytes and arm the talkspurt-start marker bit (`M = true`) on the next
    /// emitted packet (RFC 3551 section 4.1).
    ///
    /// Sequence number and timestamp continuity are preserved; call after a stream discontinuity
    /// or silence suppression gap.
    pub fn reset(&mut self) {
        self.pending.clear();
        self.marker_next = true;
    }

    /// Packetize encoded G.711 μ-law bytes into `pool`, replacing its contents.
    ///
    /// Emits zero or more packets of exact payload length [`Self::packet_bytes`]. Any remaining
    /// bytes fewer than one packet are retained internally and prepended to the next call.
    /// Total: never panics on any input slice.
    pub fn packetize(&mut self, mut ulaw: &[u8], pool: &mut PacketPool) {
        pool.clear();
        if !self.pending.is_empty() {
            let needed = self.packet_bytes - self.pending.len();
            if let Some((head, tail)) = ulaw.split_at_checked(needed) {
                emit_packet(
                    &mut self.stream,
                    &mut self.marker_next,
                    &mut self.timestamp,
                    self.packet_samples,
                    pool,
                    &[&self.pending, head],
                );
                self.pending.clear();
                ulaw = tail;
            } else {
                self.pending.extend_from_slice(ulaw);
                return;
            }
        }
        let mut chunks = ulaw.chunks_exact(self.packet_bytes);
        for chunk in &mut chunks {
            emit_packet(
                &mut self.stream,
                &mut self.marker_next,
                &mut self.timestamp,
                self.packet_samples,
                pool,
                &[chunk],
            );
        }
        self.pending.extend_from_slice(chunks.remainder());
    }
}

fn emit_packet(
    stream: &mut Stream, marker_next: &mut bool, timestamp: &mut u32, packet_samples: u32,
    pool: &mut PacketPool, parts: &[&[u8]],
) {
    let marker = *marker_next;
    *marker_next = false;
    let ts = *timestamp;
    *timestamp = timestamp.wrapping_add(packet_samples);
    stream.emit(pool, marker, ts, parts);
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::rtp::Header;

    fn config(mtu: usize, initial_sequence: u16) -> StreamConfig {
        StreamConfig {
            payload_type: PAYLOAD_TYPE,
            ssrc: 0x0A0B_0C0D,
            mtu,
            initial_sequence,
        }
    }

    #[test]
    fn config_validation_and_bounds() {
        assert_eq!(
            PcmuPacketizer::with_packet_bytes(config(1400, 0), 0, 79).unwrap_err(),
            PcmuError::InvalidPacketBytes {
                size: 79,
                min: MIN_PACKET_BYTES,
                max: MAX_PACKET_BYTES,
            }
        );
        assert_eq!(
            PcmuPacketizer::with_packet_bytes(config(1500, 0), 0, 1401).unwrap_err(),
            PcmuError::InvalidPacketBytes {
                size: 1401,
                min: MIN_PACKET_BYTES,
                max: MAX_PACKET_BYTES,
            }
        );
        assert_eq!(
            PcmuPacketizer::new(config(171, 0), 0).unwrap_err(),
            PcmuError::Config(ConfigError::MtuTooSmall { mtu: 171, min: 172 })
        );
        assert_eq!(
            PcmuPacketizer::new(
                StreamConfig {
                    payload_type: 128,
                    ..config(1400, 0)
                },
                0,
            )
            .unwrap_err(),
            PcmuError::Config(ConfigError::PayloadType(128))
        );

        let min_pkt = PcmuPacketizer::with_packet_bytes(config(92, 0), 0, 80).unwrap();
        assert_eq!(min_pkt.packet_bytes(), 80);
        let max_pkt = PcmuPacketizer::with_packet_bytes(config(1412, 0), 0, 1400).unwrap();
        assert_eq!(max_pkt.packet_bytes(), 1400);
        let exact_default = PcmuPacketizer::new(config(172, 10), 500).unwrap();
        assert_eq!(exact_default.packet_bytes(), DEFAULT_PACKET_BYTES);
        assert_eq!(exact_default.next_sequence(), 10);
        assert_eq!(exact_default.next_timestamp(), 500);
        assert_eq!(exact_default.pending_len(), 0);
    }

    #[test]
    fn golden_20ms_packets_marker_wrapping_and_reset() {
        let start_seq = u16::MAX;
        let start_ts = u32::MAX - 159;
        let mut packetizer = PcmuPacketizer::new(config(1400, start_seq), start_ts).unwrap();
        let mut pool = PacketPool::new();

        // Two 20 ms frames = 320 bytes.
        let frame: Vec<u8> = (0..320_u16)
            .map(|i| u8::try_from(i % 256).unwrap())
            .collect();
        packetizer.packetize(&frame, &mut pool);
        assert_eq!(pool.len(), 2);

        let p0 = pool.get(0).unwrap();
        assert_eq!(p0.len(), HEADER_LEN + 160);
        let h0 = Header::decode(p0).unwrap();
        assert_eq!(
            h0,
            Header {
                marker: true,
                payload_type: PAYLOAD_TYPE,
                sequence: u16::MAX,
                timestamp: start_ts,
                ssrc: 0x0A0B_0C0D,
            }
        );
        assert_eq!(&p0[HEADER_LEN..], &frame[..160]);

        let p1 = pool.get(1).unwrap();
        assert_eq!(p1.len(), HEADER_LEN + 160);
        let h1 = Header::decode(p1).unwrap();
        assert_eq!(
            h1,
            Header {
                marker: false,
                payload_type: PAYLOAD_TYPE,
                sequence: 0,
                timestamp: 0,
                ssrc: 0x0A0B_0C0D,
            }
        );
        assert_eq!(&p1[HEADER_LEN..], &frame[160..320]);
        assert_eq!(packetizer.next_sequence(), 1);
        assert_eq!(packetizer.next_timestamp(), 160);
        assert_eq!(packetizer.pending_len(), 0);

        // Partial bytes accumulate across calls, then reset discards them and re-arms M=true.
        packetizer.packetize(&[0xFF; 50], &mut pool);
        assert!(pool.is_empty());
        assert_eq!(packetizer.pending_len(), 50);

        packetizer.packetize(&[0xEE; 40], &mut pool);
        assert!(pool.is_empty());
        assert_eq!(packetizer.pending_len(), 90);

        packetizer.reset();
        assert_eq!(packetizer.pending_len(), 0);
        assert_eq!(packetizer.next_sequence(), 1);
        assert_eq!(packetizer.next_timestamp(), 160);

        let after_reset = vec![0xAA; 160];
        packetizer.packetize(&after_reset, &mut pool);
        assert_eq!(pool.len(), 1);
        let h2 = Header::decode(pool.get(0).unwrap()).unwrap();
        assert!(h2.marker);
        assert_eq!(h2.sequence, 1);
        assert_eq!(h2.timestamp, 160);
        assert_eq!(&pool.get(0).unwrap()[HEADER_LEN..], &after_reset[..]);
    }

    #[test]
    fn steady_state_reuses_pool_and_pending_without_reallocation() {
        let mut packetizer = PcmuPacketizer::new(config(1400, 0), 0).unwrap();
        let mut pool = PacketPool::with_capacity(512, 4);
        let chunk = vec![0xFF; 160];
        packetizer.packetize(&chunk, &mut pool);
        let pending_ptr = packetizer.pending.as_ptr();
        let pending_cap = packetizer.pending.capacity();
        let pool_ptr = pool.get(0).unwrap().as_ptr();

        // Feed 100 then 220 bytes across two calls so both carryover and direct paths run.
        packetizer.packetize(&chunk[..100], &mut pool);
        packetizer.packetize(&vec![0x55; 220], &mut pool);
        assert_eq!(pool.len(), 2);
        assert_eq!(packetizer.pending.as_ptr(), pending_ptr);
        assert_eq!(packetizer.pending.capacity(), pending_cap);
        assert_eq!(pool.get(0).unwrap().as_ptr(), pool_ptr);
    }

    fn collect_packets(
        pool: &PacketPool, cfg: StreamConfig, packet_bytes: usize, init_seq: u16, init_ts: u32,
        emitted_count: &mut usize, reassembled: &mut Vec<u8>,
    ) {
        for pkt in pool.iter() {
            let hdr = Header::decode(pkt).unwrap();
            assert_eq!(hdr.payload_type, PAYLOAD_TYPE);
            assert_eq!(hdr.ssrc, cfg.ssrc);
            assert_eq!(hdr.marker, *emitted_count == 0);
            let seq_delta = u16::try_from(*emitted_count % 65_536).unwrap();
            assert_eq!(hdr.sequence, init_seq.wrapping_add(seq_delta));
            let ts_delta = u32::try_from(*emitted_count * packet_bytes).unwrap();
            assert_eq!(hdr.timestamp, init_ts.wrapping_add(ts_delta));
            assert_eq!(pkt.len(), HEADER_LEN + packet_bytes);
            reassembled.extend_from_slice(&pkt[HEADER_LEN..]);
            *emitted_count += 1;
        }
    }

    proptest! {
        #[test]
        fn arbitrary_chunk_splits_preserve_stream_and_headers(
            data in proptest::collection::vec(any::<u8>(), 0..1024),
            splits in proptest::collection::vec(0usize..256, 0..16),
            packet_bytes in MIN_PACKET_BYTES..=400,
            init_seq: u16,
            init_ts: u32,
        ) {
            let cfg = config(HEADER_LEN + packet_bytes, init_seq);
            let mut packetizer =
                PcmuPacketizer::with_packet_bytes(cfg, init_ts, packet_bytes).unwrap();
            let mut pool = PacketPool::new();
            let mut reassembled = Vec::new();
            let mut emitted_count = 0_usize;

            let mut offset = 0_usize;
            for step in splits {
                let end = offset.saturating_add(step).min(data.len());
                packetizer.packetize(&data[offset..end], &mut pool);
                collect_packets(
                    &pool,
                    cfg,
                    packet_bytes,
                    init_seq,
                    init_ts,
                    &mut emitted_count,
                    &mut reassembled,
                );
                offset = end;
            }
            packetizer.packetize(&data[offset..], &mut pool);
            collect_packets(
                &pool,
                cfg,
                packet_bytes,
                init_seq,
                init_ts,
                &mut emitted_count,
                &mut reassembled,
            );

            let expected_packets = data.len() / packet_bytes;
            prop_assert_eq!(emitted_count, expected_packets);
            prop_assert_eq!(packetizer.pending_len(), data.len() % packet_bytes);
            prop_assert_eq!(reassembled, &data[..expected_packets * packet_bytes]);
        }
    }
}
