//! Camera audio (16-bit mono PCM): through WASAPI on Windows, which resamples to the device format;
//! through an AudioQueue on macOS; through a windowless ffplay on Linux.

#[cfg(windows)]
use windows::Win32::Media::Audio::*;
#[cfg(windows)]
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

#[cfg(windows)]
pub struct Audio {
    client: IAudioClient,
    render: IAudioRenderClient,
    rate: u32,
}

#[cfg(windows)]
impl Audio {
    pub fn new(rate: u32) -> Result<Audio, String> {
        let err = |e: windows::core::Error| format!("audio: {}", e.message());
        unsafe {
            let en: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(err)?;
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).map_err(err)?;
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(err)?;
            let fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 1,
                nSamplesPerSec: rate,
                nAvgBytesPerSec: rate * 2,
                nBlockAlign: 2,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    2_000_000, // 200 ms buffer
                    0,
                    &fmt,
                    None,
                )
                .map_err(err)?;
            let render = client.GetService().map_err(err)?;
            client.Start().map_err(err)?;
            Ok(Audio {
                client,
                render,
                rate,
            })
        }
    }

    pub fn play(&self, pcm: &[i16]) {
        unsafe {
            let (Ok(size), Ok(pad)) =
                (self.client.GetBufferSize(), self.client.GetCurrentPadding())
            else {
                return;
            };
            if pad > self.rate * 3 / 10 {
                return; // keep delay under ~300 ms: drop rather than fall behind
            }
            let n = (size - pad).min(pcm.len() as u32);
            if n == 0 {
                return;
            }
            if let Ok(p) = self.render.GetBuffer(n) {
                std::ptr::copy_nonoverlapping(pcm.as_ptr(), p as *mut i16, n as usize);
                let _ = self.render.ReleaseBuffer(n, 0);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for Audio {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

#[cfg(target_os = "macos")]
mod audio_queue {
    use std::ffi::c_void;

    #[repr(C)]
    pub struct AudioStreamBasicDescription {
        pub sample_rate: f64,
        pub format_id: u32,
        pub format_flags: u32,
        pub bytes_per_packet: u32,
        pub frames_per_packet: u32,
        pub bytes_per_frame: u32,
        pub channels_per_frame: u32,
        pub bits_per_channel: u32,
        pub reserved: u32,
    }

    #[repr(C)]
    pub struct AudioQueueBuffer {
        pub capacity: u32,
        pub data: *mut c_void,
        pub byte_size: u32,
        pub user_data: *mut c_void,
        pub packet_description_capacity: u32,
        pub packet_descriptions: *mut c_void,
        pub packet_description_count: u32,
    }

    pub type AudioQueueRef = *mut c_void;
    pub type OutputCallback = extern "C" fn(*mut c_void, AudioQueueRef, *mut AudioQueueBuffer);

    #[link(name = "AudioToolbox", kind = "framework")]
    unsafe extern "C" {
        pub fn AudioQueueNewOutput(
            format: *const AudioStreamBasicDescription,
            callback: OutputCallback,
            user_data: *mut c_void,
            callback_run_loop: *const c_void,
            callback_run_loop_mode: *const c_void,
            flags: u32,
            queue_out: *mut AudioQueueRef,
        ) -> i32;
        pub fn AudioQueueAllocateBuffer(
            queue: AudioQueueRef,
            byte_size: u32,
            buffer_out: *mut *mut AudioQueueBuffer,
        ) -> i32;
        pub fn AudioQueueEnqueueBuffer(
            queue: AudioQueueRef,
            buffer: *mut AudioQueueBuffer,
            packet_description_count: u32,
            packet_descriptions: *const c_void,
        ) -> i32;
        pub fn AudioQueueStart(queue: AudioQueueRef, start_time: *const c_void) -> i32;
        pub fn AudioQueueDispose(queue: AudioQueueRef, immediate: u8) -> i32;
    }
}

/// Samples waiting for the AudioQueue, which pulls them on its own thread.
#[cfg(target_os = "macos")]
type Pending = std::sync::Mutex<std::collections::VecDeque<i16>>;

#[cfg(target_os = "macos")]
pub struct Audio {
    queue: audio_queue::AudioQueueRef,
    pending: *const Pending, // owned (a leaked Box, freed in Drop); shared with the callback
    rate: u32,
}

#[cfg(target_os = "macos")]
impl Audio {
    pub fn new(rate: u32) -> Result<Audio, String> {
        use audio_queue::*;
        let format = AudioStreamBasicDescription {
            sample_rate: rate as f64,
            format_id: u32::from_be_bytes(*b"lpcm"),
            format_flags: 4 | 8, // signed integer, packed
            bytes_per_packet: 2,
            frames_per_packet: 1,
            bytes_per_frame: 2,
            channels_per_frame: 1,
            bits_per_channel: 16,
            reserved: 0,
        };
        let pending = Box::into_raw(Box::new(Pending::default()));
        let mut queue = std::ptr::null_mut();
        let status = unsafe {
            AudioQueueNewOutput(
                &format,
                fill_buffer,
                pending as *mut _,
                std::ptr::null(),
                std::ptr::null(),
                0,
                &mut queue,
            )
        };
        let audio = Audio {
            queue,
            pending,
            rate,
        };
        if status != 0 {
            return Err(format!("audio: AudioQueue error {status}"));
        }
        // three 20 ms buffers, primed with silence, keep the delay low
        let buffer_bytes = (rate / 50 * 2).max(64);
        for _ in 0..3 {
            let mut buffer = std::ptr::null_mut();
            if unsafe { AudioQueueAllocateBuffer(queue, buffer_bytes, &mut buffer) } != 0 {
                return Err("audio: no AudioQueue buffer".into());
            }
            fill_buffer(pending as *mut _, queue, buffer);
        }
        match unsafe { AudioQueueStart(queue, std::ptr::null()) } {
            0 => Ok(audio),
            status => Err(format!("audio: AudioQueue start error {status}")),
        }
    }

    pub fn play(&self, pcm: &[i16]) {
        let mut pending = unsafe { &*self.pending }
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending.len() > self.rate as usize * 3 / 10 {
            return; // keep delay under ~300 ms: drop rather than fall behind
        }
        pending.extend(pcm);
    }
}

/// AudioQueue callback: refills `buffer` from the pending samples (silence when there are none)
/// and hands it back.
#[cfg(target_os = "macos")]
extern "C" fn fill_buffer(
    pending: *mut std::ffi::c_void,
    queue: audio_queue::AudioQueueRef,
    buffer: *mut audio_queue::AudioQueueBuffer,
) {
    unsafe {
        let pending = &*(pending as *const Pending);
        let buffer = &mut *buffer;
        let samples =
            std::slice::from_raw_parts_mut(buffer.data as *mut i16, buffer.capacity as usize / 2);
        let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
        for sample in samples.iter_mut() {
            *sample = pending.pop_front().unwrap_or(0);
        }
        buffer.byte_size = buffer.capacity;
        audio_queue::AudioQueueEnqueueBuffer(queue, buffer, 0, std::ptr::null());
    }
}

#[cfg(target_os = "macos")]
impl Drop for Audio {
    fn drop(&mut self) {
        unsafe {
            if !self.queue.is_null() {
                audio_queue::AudioQueueDispose(self.queue, 1); // stops the callbacks first
            }
            drop(Box::from_raw(self.pending as *mut Pending));
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub struct Audio {
    player: std::process::Child,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl Audio {
    pub fn new(rate: u32) -> Result<Audio, String> {
        use std::process::{Command, Stdio};
        let exe = crate::player::ffplay_path().ok_or("audio needs ffplay (install FFmpeg)")?;
        // raw s16le is mono unless told otherwise; -autoexit ends it when HikView closes the pipe
        let player = Command::new(exe)
            .args([
                "-hide_banner",
                "-loglevel",
                "quiet",
                "-nodisp",
                "-autoexit",
                "-fflags",
                "nobuffer",
                "-flags",
                "low_delay",
                "-f",
                "s16le",
                "-sample_rate",
                &rate.to_string(),
                "-i",
                "pipe:0",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("audio: could not start ffplay: {e}"))?;
        Ok(Audio { player })
    }

    // ponytail: no drop-when-behind like the WASAPI path; ffplay's own queue sets the delay
    pub fn play(&self, pcm: &[i16]) {
        use std::io::Write;
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        if let Some(mut stdin) = self.player.stdin.as_ref() {
            let _ = stdin.write_all(&bytes);
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
impl Drop for Audio {
    fn drop(&mut self) {
        let _ = self.player.kill();
    }
}
