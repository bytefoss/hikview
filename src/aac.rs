//! AAC camera audio: RTP (RFC 3640, AAC-hbr) -> access units -> AAC decoder -> 16-bit mono PCM.
//! The decoder is Windows' own on Windows, symphonia's (AAC-LC) on macOS and Linux.

use crate::net::Track;
#[cfg(windows)]
use crate::video::find_mft;
#[cfg(windows)]
use std::mem::ManuallyDrop;
#[cfg(windows)]
use windows::Win32::Media::MediaFoundation::*;

/// Splits an RFC 3640 payload into AAC access units (AU-headers of `size_len` + `index_len` bits).
pub fn split_aus(p: &[u8], size_len: u32, index_len: u32) -> Vec<&[u8]> {
    let mut out = vec![];
    if p.len() < 2 {
        return out;
    }
    let hdr_bits = u16::from_be_bytes([p[0], p[1]]) as usize;
    let hdr_bytes = hdr_bits.div_ceil(8);
    let per = (size_len + index_len) as usize;
    if per == 0 || 2 + hdr_bytes > p.len() {
        return out;
    }
    let (hdrs, mut data) = (&p[2..2 + hdr_bytes], &p[2 + hdr_bytes..]);
    let bit = |i: usize| (hdrs[i / 8] >> (7 - i % 8)) & 1;
    for h in 0..hdr_bits / per {
        let size = (0..size_len as usize).fold(0usize, |v, b| v << 1 | bit(h * per + b) as usize);
        if size > data.len() {
            break;
        }
        out.push(&data[..size]);
        data = &data[size..];
    }
    out
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok())
        .collect()
}

#[cfg(windows)]
pub struct Aac {
    dec: IMFTransform,
    chans: u32,
    pub rate: u32,
    size_len: u32,
    index_len: u32,
    out_size: u32,
}

#[cfg(not(windows))]
pub struct Aac {
    dec: symphonia::default::codecs::AacDecoder,
    pub rate: u32,
    size_len: u32,
    index_len: u32,
    decoded: Vec<i16>,
}

impl Aac {
    /// From an SDP MPEG4-GENERIC track; `asc` is the AudioSpecificConfig (SDP `config=`).
    pub fn new(t: &Track) -> Result<Aac, String> {
        let asc = unhex(t.param("config").ok_or("AAC stream without config")?);
        let num = |n: &str, d: u32| t.param(n).and_then(|v| v.parse().ok()).unwrap_or(d);
        Self::with_config(
            &asc,
            t.rate,
            t.chans.max(1),
            num("sizelength", 13),
            num("indexlength", 3),
        )
    }

    /// Decodes one RTP payload; appends mono PCM to `pcm`.
    pub fn feed(&mut self, payload: &[u8], pcm: &mut Vec<i16>) {
        for au in split_aus(payload, self.size_len, self.index_len) {
            self.decode(au, pcm);
        }
    }
}

#[cfg(windows)]
impl Aac {
    pub fn with_config(
        asc: &[u8],
        rate: u32,
        chans: u32,
        size_len: u32,
        index_len: u32,
    ) -> Result<Aac, String> {
        let err = |e: windows::core::Error| format!("AAC decoder: {}", e.message());
        let dec = find_mft(
            MFT_CATEGORY_AUDIO_DECODER,
            MFMediaType_Audio,
            MFAudioFormat_AAC,
        )
        .ok_or("Windows has no AAC decoder")?;
        unsafe {
            let t = MFCreateMediaType().map_err(err)?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(err)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).map_err(err)?;
            t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)
                .map_err(err)?;
            t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, chans).map_err(err)?;
            t.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).map_err(err)?; // raw access units
            t.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0xFE)
                .map_err(err)?;
            // HEAACWAVEINFO after WAVEFORMATEX: payload type, profile, struct type, reserved (12 bytes), then the ASC
            let mut ud = vec![0u8; 12];
            ud[2..4].copy_from_slice(&0xFEu16.to_le_bytes());
            ud.extend_from_slice(asc);
            t.SetBlob(&MF_MT_USER_DATA, &ud).map_err(err)?;
            dec.SetInputType(0, &t, 0).map_err(err)?;
            let mut a = Aac {
                dec,
                chans,
                rate,
                size_len,
                index_len,
                out_size: 0,
            };
            a.set_output()?;
            let _ = a.dec.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            Ok(a)
        }
    }

    /// Picks 16-bit PCM output (again after the decoder reports a format change).
    fn set_output(&mut self) -> Result<(), String> {
        unsafe {
            for i in 0.. {
                let Ok(o) = self.dec.GetOutputAvailableType(0, i) else {
                    break;
                };
                if o.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFAudioFormat_PCM)
                    && o.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).ok() == Some(16)
                {
                    self.dec
                        .SetOutputType(0, &o, 0)
                        .map_err(|e| format!("AAC decoder: {}", e.message()))?;
                    self.rate = o
                        .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                        .unwrap_or(self.rate);
                    self.chans = o
                        .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                        .unwrap_or(self.chans)
                        .max(1);
                    self.out_size = self
                        .dec
                        .GetOutputStreamInfo(0)
                        .map_or(0, |i| i.cbSize)
                        .max(16384);
                    return Ok(());
                }
            }
        }
        Err("AAC decoder has no 16-bit output".into())
    }

    pub fn decode(&mut self, au: &[u8], pcm: &mut Vec<i16>) {
        unsafe {
            let Ok(buf) = MFCreateMemoryBuffer(au.len() as u32) else {
                return;
            };
            let mut p = std::ptr::null_mut();
            if buf.Lock(&mut p, None, None).is_err() {
                return;
            }
            std::ptr::copy_nonoverlapping(au.as_ptr(), p, au.len());
            let _ = buf.Unlock();
            let _ = buf.SetCurrentLength(au.len() as u32);
            let Ok(s) = MFCreateSample() else { return };
            let _ = s.AddBuffer(&buf);
            if self.dec.ProcessInput(0, &s, 0).is_err() {
                return; // corrupt or unexpected frame: skip it
            }
            loop {
                let (Ok(os), Ok(ob)) = (MFCreateSample(), MFCreateMemoryBuffer(self.out_size))
                else {
                    return;
                };
                let _ = os.AddBuffer(&ob);
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(Some(os)),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0;
                let r = self.dec.ProcessOutput(0, &mut out, &mut status);
                drop(ManuallyDrop::take(&mut out[0].pSample));
                drop(ManuallyDrop::take(&mut out[0].pEvents));
                match r {
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        if self.set_output().is_err() {
                            return;
                        }
                        continue;
                    }
                    Err(_) => return, // needs more input
                    Ok(()) => {}
                }
                let (mut q, mut len) = (std::ptr::null_mut(), 0u32);
                if ob.Lock(&mut q, None, Some(&mut len)).is_ok() {
                    let s = std::slice::from_raw_parts(q as *const i16, len as usize / 2);
                    match self.chans {
                        1 => pcm.extend_from_slice(s),
                        n => {
                            pcm.extend(s.chunks_exact(n as usize).map(|f| {
                                (f.iter().map(|&x| x as i32).sum::<i32>() / n as i32) as i16
                            }))
                        }
                    }
                    let _ = ob.Unlock();
                }
            }
        }
    }
}

#[cfg(not(windows))]
impl Aac {
    pub fn with_config(
        asc: &[u8],
        rate: u32,
        _chans: u32,
        size_len: u32,
        index_len: u32,
    ) -> Result<Aac, String> {
        use symphonia::core::codecs::audio::{
            AudioCodecParameters, AudioDecoderOptions, well_known::CODEC_ID_AAC,
        };
        let mut params = AudioCodecParameters::new();
        params.for_codec(CODEC_ID_AAC).with_sample_rate(rate);
        params.extra_data = Some(asc.into()); // the decoder reads rate and channels from the ASC
        let dec = symphonia::default::codecs::AacDecoder::try_new(
            &params,
            &AudioDecoderOptions::default(),
        )
        .map_err(|e| format!("AAC decoder: {e}"))?;
        Ok(Aac {
            dec,
            rate,
            size_len,
            index_len,
            decoded: vec![],
        })
    }

    pub fn decode(&mut self, au: &[u8], pcm: &mut Vec<i16>) {
        use symphonia::core::codecs::audio::AudioDecoder;
        use symphonia::core::packet::PacketRef;
        let packet = PacketRef::new(0, 0.into(), 0u32.into(), au);
        let Ok(buf) = self.dec.decode_ref(&packet) else {
            return; // corrupt or unexpected frame: skip it
        };
        self.rate = buf.spec().rate();
        let chans = buf.spec().channels().count().max(1);
        buf.copy_to_vec_interleaved(&mut self.decoded);
        match chans {
            1 => pcm.extend_from_slice(&self.decoded),
            n => pcm.extend(
                self.decoded
                    .chunks_exact(n)
                    .map(|f| (f.iter().map(|&x| x as i32).sum::<i32>() / n as i32) as i16),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3640_two_aus() {
        // AU-headers-length 32 bits: (size 3, idx 0), (size 2, idx 0)
        let p = [0x00, 0x20, 0x00, 0x18, 0x00, 0x10, 1, 2, 3, 4, 5];
        assert_eq!(split_aus(&p, 13, 3), vec![&[1u8, 2, 3][..], &[4, 5]]);
    }

    /// Decodes a real AAC clip (ffmpeg-made, ADTS framing stripped) through the platform's decoder.
    #[test]
    fn decodes_aac() {
        let Ok(adts) = std::fs::read(std::env::var("HIKVIEW_AAC_TEST").unwrap_or_default()) else {
            eprintln!("skipped: set HIKVIEW_AAC_TEST to an ADTS .aac file");
            return;
        };
        #[cfg(windows)]
        crate::video::mf_startup();
        let (prof, fi, ch) = (
            (adts[2] >> 6) + 1,
            (adts[2] >> 2) & 0xF,
            ((adts[2] & 1) << 2) | (adts[3] >> 6),
        );
        let asc = (((prof as u16) << 11) | ((fi as u16) << 7) | ((ch as u16) << 3)).to_be_bytes();
        let rate = [
            96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
        ][fi as usize];
        let mut a = Aac::with_config(&asc, rate, ch as u32, 13, 3).unwrap();
        let (mut i, mut pcm) = (0, vec![]);
        while i + 7 <= adts.len() {
            let len = (((adts[i + 3] & 3) as usize) << 11)
                | ((adts[i + 4] as usize) << 3)
                | (adts[i + 5] as usize >> 5);
            let hl = if adts[i + 1] & 1 == 1 { 7 } else { 9 };
            a.decode(&adts[i + hl..i + len], &mut pcm);
            i += len;
        }
        let rms =
            (pcm.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / pcm.len().max(1) as f64).sqrt();
        eprintln!(
            "decoded {} samples at {} Hz, rms {rms:.0}",
            pcm.len(),
            a.rate
        );
        assert!(pcm.len() as u32 > rate * 3 / 2 && rms > 1000.0);
    }
}
