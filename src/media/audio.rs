//! Pure-Rust ITU-T G.711 μ-law (`PCMU`) codec and fixed-point PCM resampler.
//!
//! Converts interleaved 16-bit signed PCM from common USB Audio Class (`UAC`) sample rates
//! (`8_000`, `16_000`, `24_000`, `32_000`, `44_100`, `48_000` Hz, mono or stereo) into `8_000` Hz
//! mono linear PCM via an exact rational area-averaging (box) anti-aliasing downsampler, and
//! encodes/decodes ITU-T G.711 μ-law (`PCMU`) octets bit-exact against ITU-T G.711 Table 2a.
//!
//! All helpers are total (panic-free) and reuse caller-owned output buffers so steady-state audio
//! frames allocate nothing.
//!
//! References:
//! - ITU-T Recommendation G.711 (11/1988), Pulse code modulation (PCM) of voice frequencies,
//!   Table 2a / Table 2b (μ-law encoding and decoding)
//! - [RTP Profile for Audio and Video Conferences with Minimal Control, RFC 3551](https://www.rfc-editor.org/rfc/rfc3551),
//!   section 4.5.14 (`PCMU`, 8 kHz, 20 ms default packetization)

use thiserror::Error;

/// Sample rate of ITU-T G.711 `PCMU` audio in hertz (RFC 3551).
pub const PCMU_SAMPLE_RATE: u32 = 8_000;

/// Default 20 ms `PCMU` frame size in samples (and octets) at 8 kHz (RFC 3551 §4.5.14).
pub const PCMU_FRAME_SAMPLES: usize = 160;

/// G.711 μ-law additive bias in 16-bit linear units (`33 << 2 = 132`).
const ULAW_BIAS_U16: u16 = 0x84;
/// G.711 μ-law additive bias as `i16`.
const ULAW_BIAS_I16: i16 = 0x84;
/// Largest 16-bit linear magnitude before clipping (`32767 - 132 = 32635`).
const ULAW_CLIP: u16 = 32_635;

/// Errors returned by audio resampling.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudioError {
    /// Input sample rate is outside the supported UAC set (`8_000`, `16_000`, `24_000`,
    /// `32_000`, `44_100`, `48_000` Hz).
    #[error("unsupported audio sample rate: {0} Hz")]
    UnsupportedSampleRate(u32),
    /// Channel count is neither mono (`1`) nor stereo (`2`).
    #[error("unsupported audio channel count: {0} (expected 1 or 2)")]
    UnsupportedChannels(u8),
    /// Interleaved stereo PCM input has an odd number of samples.
    #[error("interleaved PCM length {len} is not a multiple of {channels} channel(s)")]
    MisalignedInterleavedInput {
        /// Number of `i16` samples supplied.
        len: usize,
        /// Configured channel count.
        channels: u8,
    },
}

/// Encode one linear 16-bit signed PCM sample into an ITU-T G.711 μ-law octet.
///
/// Bit-exact against ITU-T G.711 Table 2a: positive values (including `0`) carry wire sign bit
/// `1` (`0xFF` for `0`, `0x80` for `+32767`), negative values carry wire sign bit `0` (`0x7F`
/// for `-1..=-3`, `0x00` for `-32768`), and encoding is odd-symmetric for all `s` in
/// `1..=32767`.
#[must_use]
pub const fn encode_ulaw_sample(sample: i16) -> u8 {
    let sign: u8 = if sample < 0 { 0x80 } else { 0x00 };
    let mag = sample.unsigned_abs();
    let clamped = if mag > ULAW_CLIP { ULAW_CLIP } else { mag };
    let biased = clamped + ULAW_BIAS_U16;
    // `biased` is in `0x0084..=0x7FFF`, so `leading_zeros()` is always in `1..=8`
    // and `exponent` is always in `0..=7`.
    let exponent = (8_u32.saturating_sub(biased.leading_zeros()) & 0x07) as u8;
    let mantissa = ((biased >> (exponent + 3)) & 0x0F) as u8;
    !(sign | (exponent << 4) | mantissa)
}

/// Decode one ITU-T G.711 μ-law octet into a linear 16-bit signed PCM sample.
///
/// Bit-exact against ITU-T G.711 Table 2b: both `+0` (`0xFF`) and `-0` (`0x7F`) decode to `0`,
/// `0x80` decodes to `+32124`, and `0x00` decodes to `-32124`.
#[must_use]
pub const fn decode_ulaw_sample(code: u8) -> i16 {
    let inverted = !code;
    let exponent = (inverted >> 4) & 0x07;
    let mantissa = (inverted & 0x0F) as i16;
    // Maximum intermediate value is `((15 << 3) + 132) << 7 = 32256`, which fits in `i16`.
    let magnitude = (((mantissa << 3) + ULAW_BIAS_I16) << exponent) - ULAW_BIAS_I16;
    if inverted & 0x80 != 0 {
        -magnitude
    } else {
        magnitude
    }
}

/// Encode linear 16-bit PCM samples into ITU-T G.711 μ-law octets, replacing `out`.
///
/// Clears `out` before writing and reuses its existing allocation when capacity is sufficient.
pub fn encode_ulaw_into(pcm: &[i16], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(pcm.len());
    out.extend(pcm.iter().map(|&sample| encode_ulaw_sample(sample)));
}

/// Decode ITU-T G.711 μ-law octets into linear 16-bit signed PCM samples, replacing `out`.
///
/// Clears `out` before writing and reuses its existing allocation when capacity is sufficient.
pub fn decode_ulaw_into(ulaw: &[u8], out: &mut Vec<i16>) {
    out.clear();
    out.reserve(ulaw.len());
    out.extend(ulaw.iter().map(|&code| decode_ulaw_sample(code)));
}

/// Reduced numerator and denominator for `44_100 / 8_000` Hz resampling (`441 / 80`).
const FRAC_44100_NUM: u16 = 441;
const FRAC_44100_DEN: u16 = 80;
const FRAC_44100_MONO_DIVISOR: i32 = FRAC_44100_NUM as i32;
const FRAC_44100_STEREO_DIVISOR: i32 = FRAC_44100_MONO_DIVISOR * 2;

/// Exact reduced ratio (`input_rate_hz / 8_000`) supported by [`PcmResampler`].
#[derive(Debug, Clone, Copy)]
enum Ratio {
    /// Integer decimation factor (`den == 1`), e.g. `6` for `48_000` Hz.
    Integer(u16),
    /// `44_100 / 8_000 = 441 / 80`.
    Frac44100,
}

impl Ratio {
    fn num_den(self) -> (u16, u16) {
        match self {
            Self::Integer(num) => (num, 1),
            Self::Frac44100 => (FRAC_44100_NUM, FRAC_44100_DEN),
        }
    }
}

/// Pure-Rust integer area-averaging downsampler from UAC PCM to `8_000` Hz mono `i16`.
///
/// Supports `8_000`, `16_000`, `24_000`, `32_000`, `44_100`, and `48_000` Hz inputs in mono
/// (`1`) or interleaved stereo (`2`). Uses exact rational bin weights (`input_rate / 8_000`
/// reduced to lowest terms, e.g. `441 / 80` for `44.1 kHz` and `6 / 1` for `48 kHz`) so
/// long-running streams have zero cumulative sample-rate drift and splitting input across
/// arbitrary frame-aligned chunks produces bit-identical output.
#[derive(Debug, Clone)]
pub struct PcmResampler {
    input_rate_hz: u32,
    channels: u8,
    ratio: Ratio,
    accum: i32,
    weight: u16,
}

impl PcmResampler {
    /// Create a resampler targeting [`PCMU_SAMPLE_RATE`] (`8_000` Hz) mono.
    ///
    /// # Errors
    /// - [`AudioError::UnsupportedSampleRate`] when `input_rate_hz` is not one of `8_000`,
    ///   `16_000`, `24_000`, `32_000`, `44_100`, or `48_000`
    /// - [`AudioError::UnsupportedChannels`] when `channels` is not `1` or `2`
    pub fn new(input_rate_hz: u32, channels: u8) -> Result<Self, AudioError> {
        let ratio = match input_rate_hz {
            8_000 => Ratio::Integer(1),
            16_000 => Ratio::Integer(2),
            24_000 => Ratio::Integer(3),
            32_000 => Ratio::Integer(4),
            44_100 => Ratio::Frac44100,
            48_000 => Ratio::Integer(6),
            _ => return Err(AudioError::UnsupportedSampleRate(input_rate_hz)),
        };
        if channels != 1 && channels != 2 {
            return Err(AudioError::UnsupportedChannels(channels));
        }
        Ok(Self {
            input_rate_hz,
            channels,
            ratio,
            accum: 0,
            weight: 0,
        })
    }

    /// Configured input sample rate in hertz.
    #[must_use]
    pub fn input_rate_hz(&self) -> u32 {
        self.input_rate_hz
    }

    /// Configured input channel count (`1` or `2`).
    #[must_use]
    pub fn channels(&self) -> u8 {
        self.channels
    }

    /// Reset fractional accumulator state (for example after an audio capture restart).
    pub fn reset(&mut self) {
        self.accum = 0;
        self.weight = 0;
    }

    /// Resample interleaved signed 16-bit PCM into `8_000` Hz mono samples, replacing `out`.
    ///
    /// Clears `out` before writing and reuses its allocation when capacity is already large
    /// enough. Preserves accumulator state across calls so chunk boundaries introduce no
    /// discontinuity or drift.
    ///
    /// # Errors
    /// [`AudioError::MisalignedInterleavedInput`] when configured for stereo (`channels == 2`)
    /// and `interleaved_pcm.len()` is odd; `out` is left empty and internal state is unchanged.
    pub fn resample_into(
        &mut self, interleaved_pcm: &[i16], out: &mut Vec<i16>,
    ) -> Result<(), AudioError> {
        out.clear();
        if self.channels == 1 {
            out.reserve(self.output_len_for_frames(interleaved_pcm.len()));
            match self.ratio {
                Ratio::Integer(num) => self.resample_mono_integer(interleaved_pcm, num, out),
                Ratio::Frac44100 => self.resample_fractional::<FRAC_44100_MONO_DIVISOR>(
                    interleaved_pcm.iter().map(|&sample| i32::from(sample)),
                    out,
                ),
            }
            return Ok(());
        }
        let (pairs, rem) = interleaved_pcm.as_chunks::<2>();
        if !rem.is_empty() {
            return Err(AudioError::MisalignedInterleavedInput {
                len: interleaved_pcm.len(),
                channels: self.channels,
            });
        }
        out.reserve(self.output_len_for_frames(pairs.len()));
        match self.ratio {
            Ratio::Integer(num) => self.resample_stereo_integer(pairs, num, out),
            Ratio::Frac44100 => self.resample_fractional::<FRAC_44100_STEREO_DIVISOR>(
                pairs
                    .iter()
                    .map(|&[left, right]| i32::from(left) + i32::from(right)),
                out,
            ),
        }
        Ok(())
    }

    /// Integer-ratio (`den == 1`) mono fast path, bit-identical to per-frame `push_frame`.
    fn resample_mono_integer(&mut self, samples: &[i16], num: u16, out: &mut Vec<i16>) {
        let divisor = i32::from(num);
        let mut rest = samples;
        if self.weight != 0 {
            let need = usize::from(num - self.weight).min(rest.len());
            let (head, after) = rest.split_at(need);
            for &sample in head {
                self.push_frame(num, divisor, i32::from(sample), out);
            }
            rest = after;
        }
        let blocks = rest.chunks_exact(usize::from(num));
        let tail = blocks.remainder();
        out.extend(blocks.map(|block| {
            let sum: i32 = block.iter().map(|&sample| i32::from(sample)).sum();
            round_div(sum, divisor)
        }));
        for &sample in tail {
            self.push_frame(num, divisor, i32::from(sample), out);
        }
    }

    /// Integer-ratio (`den == 1`) stereo fast path, bit-identical to per-frame `push_frame`.
    fn resample_stereo_integer(&mut self, pairs: &[[i16; 2]], num: u16, out: &mut Vec<i16>) {
        let divisor = i32::from(num) * 2;
        let mut rest = pairs;
        if self.weight != 0 {
            let need = usize::from(num - self.weight).min(rest.len());
            let (head, after) = rest.split_at(need);
            for &[left, right] in head {
                self.push_frame(num, divisor, i32::from(left) + i32::from(right), out);
            }
            rest = after;
        }
        let tail = if num == 6 {
            let (blocks, tail) = rest.as_chunks::<6>();
            out.extend(blocks.iter().map(|block| {
                let mut sum = 0_i32;
                for &[left, right] in block {
                    sum += i32::from(left) + i32::from(right);
                }
                round_div(sum, 12)
            }));
            tail
        } else {
            let blocks = rest.chunks_exact(usize::from(num));
            let tail = blocks.remainder();
            out.extend(blocks.map(|block| {
                let mut sum = 0_i32;
                for &[left, right] in block {
                    sum += i32::from(left) + i32::from(right);
                }
                round_div(sum, divisor)
            }));
            tail
        };
        for &[left, right] in tail {
            self.push_frame(num, divisor, i32::from(left) + i32::from(right), out);
        }
    }

    /// Fractional-ratio (`44.1 kHz` -> `8 kHz`) resampling loop with hoisted accumulator state
    /// and constant divisor so `round_div` lowers to multiply-shift instead of runtime division.
    fn resample_fractional<const DIVISOR: i32>(
        &mut self, frames: impl Iterator<Item = i32>, out: &mut Vec<i16>,
    ) {
        let mut accum = self.accum;
        let mut weight = self.weight;
        for mono_scaled in frames {
            step_accumulator(
                &mut accum,
                &mut weight,
                FRAC_44100_NUM,
                FRAC_44100_DEN,
                DIVISOR,
                mono_scaled,
                out,
            );
        }
        self.accum = accum;
        self.weight = weight;
    }

    fn output_len_for_frames(&self, frames: usize) -> usize {
        let (num, den) = self.ratio.num_den();
        let ticks = frames
            .saturating_mul(usize::from(den))
            .saturating_add(usize::from(self.weight));
        ticks / usize::from(num)
    }

    /// Feed one channel-summed integer-ratio input frame (`sample` or `left + right`).
    fn push_frame(&mut self, num: u16, divisor: i32, mono_scaled: i32, out: &mut Vec<i16>) {
        step_accumulator(
            &mut self.accum,
            &mut self.weight,
            num,
            1,
            divisor,
            mono_scaled,
            out,
        );
    }
}

/// Advance the fractional area-averaging accumulator by one channel-summed input frame,
/// pushing a completed output sample to `out` when a bin closes.
#[inline]
fn step_accumulator(
    accum: &mut i32, weight: &mut u16, num: u16, den: u16, divisor: i32, mono_scaled: i32,
    out: &mut Vec<i16>,
) {
    let remaining = num - *weight;
    if den < remaining {
        *accum += mono_scaled * i32::from(den);
        *weight += den;
    } else {
        let completed = *accum + mono_scaled * i32::from(remaining);
        out.push(round_div(completed, divisor));
        let spill = den - remaining;
        *accum = mono_scaled * i32::from(spill);
        *weight = spill;
    }
}

/// Divide `sum` by `divisor` with round-half-away-from-zero.
#[inline]
fn round_div(sum: i32, divisor: i32) -> i16 {
    let half = divisor / 2;
    let rounded = if sum >= 0 {
        (sum + half) / divisor
    } else {
        (sum - half) / divisor
    };
    i16::try_from(rounded).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;

    use proptest::prelude::*;

    use super::*;

    #[test]
    fn ulaw_itu_t_g711_table_2a_golden_vectors() {
        // Endpoints and zero codes.
        assert_eq!(encode_ulaw_sample(0), 0xFF);
        assert_eq!(encode_ulaw_sample(3), 0xFF);
        assert_eq!(encode_ulaw_sample(-1), 0x7F);
        assert_eq!(encode_ulaw_sample(-3), 0x7F);
        assert_eq!(encode_ulaw_sample(i16::MAX), 0x80);
        assert_eq!(encode_ulaw_sample(i16::MIN), 0x00);
        assert_eq!(encode_ulaw_sample(-i16::MAX), 0x00);

        // Chord transition boundaries from ITU-T G.711 Table 2a (14-bit decision values << 2).
        let vectors: &[(i16, u8, i16)] = &[
            (0, 0xFF, 0),
            (4, 0xFE, 8),
            (12, 0xFD, 16),
            (116, 0xF0, 120),
            (123, 0xF0, 120),
            (124, 0xEF, 132),
            (140, 0xEE, 148),
            (380, 0xDF, 396),
            (892, 0xCF, 924),
            (1_916, 0xBF, 1_980),
            (3_964, 0xAF, 4_092),
            (8_060, 0x9F, 8_316),
            (16_252, 0x8F, 16_764),
            (30_588, 0x81, 31_100),
            (31_612, 0x80, 32_124),
            (32_635, 0x80, 32_124),
            (32_767, 0x80, 32_124),
        ];
        for &(sample, expected_code, expected_decoded) in vectors {
            assert_eq!(
                encode_ulaw_sample(sample),
                expected_code,
                "positive encode mismatch at {sample}"
            );
            assert_eq!(
                decode_ulaw_sample(expected_code),
                expected_decoded,
                "positive decode mismatch at {expected_code:#04x}"
            );
            if sample > 0 {
                let neg_code = expected_code ^ 0x80;
                assert_eq!(
                    encode_ulaw_sample(-sample),
                    neg_code,
                    "negative encode mismatch at -{sample}"
                );
                assert_eq!(
                    decode_ulaw_sample(neg_code),
                    -expected_decoded,
                    "negative decode mismatch at {neg_code:#04x}"
                );
            }
        }
        assert_eq!(decode_ulaw_sample(0x7F), 0);
        assert_eq!(decode_ulaw_sample(0x00), -32_124);
    }

    #[test]
    fn ulaw_exhaustive_symmetry_monotonicity_and_idempotency() {
        let mut prev = i16::MIN;
        for raw in i32::from(i16::MIN)..=i32::from(i16::MAX) {
            let sample = i16::try_from(raw).unwrap();
            let code = encode_ulaw_sample(sample);
            let decoded = decode_ulaw_sample(code);
            assert!(
                decoded >= prev,
                "monotonicity violated at {sample}: {decoded} < {prev}"
            );
            prev = decoded;

            if sample > 0 {
                let neg_code = encode_ulaw_sample(-sample);
                assert_eq!(neg_code, code ^ 0x80, "sign symmetry failed at {sample}");
                assert_eq!(
                    decode_ulaw_sample(neg_code),
                    -decoded,
                    "decoded symmetry failed at {sample}"
                );
            }

            if sample.unsigned_abs() <= ULAW_CLIP {
                let chord = (!code >> 4) & 0x07;
                let max_step_half = 4_i32 << chord;
                let err = (i32::from(decoded) - i32::from(sample)).abs();
                assert!(
                    err <= max_step_half,
                    "quantization error {err} > {max_step_half} at {sample} (chord {chord})"
                );
            }
        }

        for code in 0_u8..=255 {
            let decoded = decode_ulaw_sample(code);
            let reencoded = encode_ulaw_sample(decoded);
            if code == 0x7F {
                assert_eq!(decoded, 0);
                assert_eq!(reencoded, 0xFF);
            } else {
                assert_eq!(reencoded, code, "idempotency failed for code {code:#04x}");
            }
        }
    }

    fn sine_sample(index: usize, freq_hz: f64, sample_rate_hz: u32, amplitude: f64) -> i16 {
        let phase =
            TAU * freq_hz * f64::from(u32::try_from(index).unwrap()) / f64::from(sample_rate_hz);
        let scaled = (phase.sin() * amplitude).round();
        // `amplitude <= 30_000.0`, so `scaled` is guaranteed within `i16::MIN..=i16::MAX`.
        format!("{scaled:.0}").parse::<i16>().unwrap()
    }

    #[test]
    fn ulaw_sine_wave_round_trip_snr() {
        // Non-subharmonic 1_020 Hz test tone (ITU-T G.712 / O.131) at 8 kHz (-6 dBFS = 16384 peak)
        // across 50 ms (400 samples) so all phases across chord intervals are sampled uniformly.
        let samples = PCMU_FRAME_SAMPLES * 2 + PCMU_FRAME_SAMPLES / 2;
        let pcm: Vec<i16> = (0..samples)
            .map(|i| sine_sample(i, 1_020.0, PCMU_SAMPLE_RATE, 16_384.0))
            .collect();
        let mut encoded = Vec::with_capacity(samples);
        let mut decoded = Vec::with_capacity(samples);
        encode_ulaw_into(&pcm, &mut encoded);
        decode_ulaw_into(&encoded, &mut decoded);
        assert_eq!(encoded.len(), samples);
        assert_eq!(decoded.len(), samples);

        let signal_power: f64 = pcm.iter().map(|&s| f64::from(s).powi(2)).sum();
        let noise_power: f64 = pcm
            .iter()
            .zip(&decoded)
            .map(|(&s, &d)| (f64::from(s) - f64::from(d)).powi(2))
            .sum();
        let snr_db = 10.0 * (signal_power / noise_power).log10();
        // ITU-T G.712 requires >= 33 dB for sinusoidal test signals; 1_020 Hz at -6 dBFS
        // measures ~36.5 dB under ITU-T G.711 μ-law.
        assert!(snr_db >= 35.0, "G.711 μ-law SNR too low: {snr_db:.2} dB");

        // Steady-state calls reuse existing allocations.
        let enc_ptr = encoded.as_ptr();
        let dec_ptr = decoded.as_ptr();
        encode_ulaw_into(&pcm, &mut encoded);
        decode_ulaw_into(&encoded, &mut decoded);
        assert_eq!(encoded.as_ptr(), enc_ptr);
        assert_eq!(decoded.as_ptr(), dec_ptr);
    }

    #[test]
    fn resampler_validation_and_accessors() {
        assert_eq!(
            PcmResampler::new(11_025, 1).unwrap_err(),
            AudioError::UnsupportedSampleRate(11_025)
        );
        assert_eq!(
            PcmResampler::new(96_000, 2).unwrap_err(),
            AudioError::UnsupportedSampleRate(96_000)
        );
        assert_eq!(
            PcmResampler::new(48_000, 0).unwrap_err(),
            AudioError::UnsupportedChannels(0)
        );
        assert_eq!(
            PcmResampler::new(48_000, 3).unwrap_err(),
            AudioError::UnsupportedChannels(3)
        );

        let mut resampler = PcmResampler::new(48_000, 2).unwrap();
        assert_eq!(resampler.input_rate_hz(), 48_000);
        assert_eq!(resampler.channels(), 2);

        let mut out = vec![42];
        assert_eq!(
            resampler.resample_into(&[1, 2, 3], &mut out),
            Err(AudioError::MisalignedInterleavedInput {
                len: 3,
                channels: 2,
            })
        );
        assert_eq!(out, Vec::<i16>::new());
    }

    #[test]
    fn resampler_exact_rates_dc_stereo_and_zero_alloc_reuse() {
        for rate in [8_000_u32, 16_000, 24_000, 32_000, 44_100, 48_000] {
            for channels in [1_u8, 2] {
                let mut resampler = PcmResampler::new(rate, channels).unwrap();
                let frames_100ms = usize::try_from(rate / 10).unwrap();
                let mut out = Vec::with_capacity(800);

                for constant in [0_i16, 1, -1, 12_345, -12_345, i16::MAX, i16::MIN] {
                    resampler.reset();
                    let input = vec![constant; frames_100ms * usize::from(channels)];
                    resampler.resample_into(&input, &mut out).unwrap();
                    assert_eq!(
                        out.len(),
                        800,
                        "100 ms output length mismatch at {rate} Hz {channels} ch"
                    );
                    assert!(
                        out.iter().all(|&s| s == constant),
                        "DC preservation failed at {rate} Hz {channels} ch for {constant}"
                    );
                }

                // Reuse check: steady-state call does not reallocate.
                let ptr = out.as_ptr();
                let cap = out.capacity();
                let input = vec![100_i16; frames_100ms * usize::from(channels)];
                resampler.resample_into(&input, &mut out).unwrap();
                assert_eq!(out.as_ptr(), ptr);
                assert_eq!(out.capacity(), cap);
            }
        }

        // Stereo downmix cancels opposite-phase L/R and averages asymmetric L/R.
        let mut stereo = PcmResampler::new(8_000, 2).unwrap();
        let mut out = Vec::new();
        stereo
            .resample_into(&[1000, -1000, 100, 300, -100, -300, 1, 0, -1, 0], &mut out)
            .unwrap();
        assert_eq!(out, vec![0, 200, -200, 1, -1]);

        // 48 kHz stereo 20 ms (960 frames) produces exactly 160 mono 8 kHz samples.
        let mut brio = PcmResampler::new(48_000, 2).unwrap();
        let input_20ms = vec![0_i16; 960 * 2];
        brio.resample_into(&input_20ms, &mut out).unwrap();
        assert_eq!(out.len(), PCMU_FRAME_SAMPLES);
    }

    #[test]
    fn resampler_integer_fast_path_rounds_half_away_from_zero() {
        // 48 kHz stereo (divisor = 12, half = 6): sums +6, -6, +5, -5.
        let mut stereo_48k = PcmResampler::new(48_000, 2).unwrap();
        let mut out = Vec::new();
        let pcm_48k = [
            6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // sum +6 -> +1
            -6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // sum -6 -> -1
            5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // sum +5 -> 0
            -5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // sum -5 -> 0
        ];
        stereo_48k.resample_into(&pcm_48k, &mut out).unwrap();
        assert_eq!(out, vec![1, -1, 0, 0]);

        // 16 kHz stereo (generic den == 1 stereo, divisor = 4, half = 2): sums +2, -2, +1, -1.
        let mut stereo_16k = PcmResampler::new(16_000, 2).unwrap();
        let pcm_16k = [2, 0, 0, 0, -2, 0, 0, 0, 1, 0, 0, 0, -1, 0, 0, 0];
        stereo_16k.resample_into(&pcm_16k, &mut out).unwrap();
        assert_eq!(out, vec![1, -1, 0, 0]);

        // 24 kHz mono (generic den == 1 mono, divisor = 3, half = 1): sums +2, -2, +1, -1.
        let mut mono_24k = PcmResampler::new(24_000, 1).unwrap();
        let pcm_24k = [2, 0, 0, -2, 0, 0, 1, 0, 0, -1, 0, 0];
        mono_24k.resample_into(&pcm_24k, &mut out).unwrap();
        assert_eq!(out, vec![1, -1, 0, 0]);
    }

    #[test]
    fn resampler_anti_aliasing_attenuates_nyquist() {
        // 24 kHz alternating +10000 / -10000 (12 kHz Nyquist, above 4 kHz target Nyquist)
        // at 48 kHz mono: box-averaging 6 samples cancels it completely to 0!
        let mut resampler = PcmResampler::new(48_000, 1).unwrap();
        let nyquist: Vec<i16> = (0..960)
            .map(|i| if i % 2 == 0 { 10_000 } else { -10_000 })
            .collect();
        let mut out = Vec::new();
        resampler.resample_into(&nyquist, &mut out).unwrap();
        assert_eq!(out.len(), 160);
        assert!(out.iter().all(|&s| s == 0));
    }

    #[test]
    fn resampler_chunk_continuity_matches_single_pass() {
        for rate in [8_000_u32, 16_000, 24_000, 32_000, 44_100, 48_000] {
            for channels in [1_u8, 2] {
                let frames = 1_103_usize;
                let input: Vec<i16> = (0..frames * usize::from(channels))
                    .map(|i| sine_sample(i, 440.0, rate, 20_000.0))
                    .collect();

                let mut single = PcmResampler::new(rate, channels).unwrap();
                let mut expected = Vec::new();
                single.resample_into(&input, &mut expected).unwrap();

                let mut chunked = PcmResampler::new(rate, channels).unwrap();
                let mut got = Vec::new();
                let mut scratch = Vec::new();
                let ch = usize::from(channels);
                let mut pos = 0;
                for step_frames in [0, 1, 3, 7, 13, 37, 111, 250] {
                    let take = step_frames * ch;
                    chunked
                        .resample_into(&input[pos..pos + take], &mut scratch)
                        .unwrap();
                    got.extend_from_slice(&scratch);
                    pos += take;
                }
                chunked.resample_into(&input[pos..], &mut scratch).unwrap();
                got.extend_from_slice(&scratch);
                assert_eq!(
                    got, expected,
                    "chunk boundary mismatch at {rate} Hz {channels} ch"
                );
            }
        }
    }

    proptest! {
        #[test]
        fn ulaw_encode_decode_never_panics(
            pcm in proptest::collection::vec(any::<i16>(), 0..512),
            ulaw in proptest::collection::vec(any::<u8>(), 0..512),
        ) {
            let mut enc = Vec::new();
            encode_ulaw_into(&pcm, &mut enc);
            prop_assert_eq!(enc.len(), pcm.len());

            let mut dec = Vec::new();
            decode_ulaw_into(&ulaw, &mut dec);
            prop_assert_eq!(dec.len(), ulaw.len());
        }

        #[test]
        fn resampler_never_panics_and_is_chunk_invariant(
            rate_idx in 0usize..6,
            channels in 1u8..=2,
            frames in proptest::collection::vec(any::<i16>(), 0..512),
            split_frames in 0usize..256,
        ) {
            let rates = [8_000_u32, 16_000, 24_000, 32_000, 44_100, 48_000];
            let rate = rates[rate_idx];
            let ch = usize::from(channels);
            let aligned_len = frames.len() - (frames.len() % ch);
            let aligned = &frames[..aligned_len];

            let mut whole = PcmResampler::new(rate, channels).unwrap();
            let mut whole_out = Vec::new();
            whole.resample_into(aligned, &mut whole_out).unwrap();

            let split_at = (split_frames * ch).min(aligned.len());
            let mut split = PcmResampler::new(rate, channels).unwrap();
            let mut part1 = Vec::new();
            let mut part2 = Vec::new();
            split.resample_into(&aligned[..split_at], &mut part1).unwrap();
            split.resample_into(&aligned[split_at..], &mut part2).unwrap();
            part1.extend_from_slice(&part2);
            prop_assert_eq!(part1, whole_out);

            // Also verify unaligned raw slice never panics.
            let mut raw = PcmResampler::new(rate, channels).unwrap();
            let mut raw_out = Vec::new();
            let _ = raw.resample_into(&frames, &mut raw_out);
        }
    }
}
