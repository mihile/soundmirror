#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::collections::VecDeque;
use std::net::{SocketAddrV4, UdpSocket};

use audiopus::{Application, Bitrate, Channels, SampleRate, coder::Encoder as OpusEncoder};
use std::sync::{Mutex, LazyLock, OnceLock, RwLock};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED, CoCreateInstance, CLSCTX_ALL, STGM_READ};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentThread, SetThreadPriority, WaitForSingleObject, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Shell::PropertiesSystem::{PROPERTYKEY, IPropertyStore};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::Media::Audio::{
    IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eRender, eConsole, IAudioClient,
    IAudioCaptureClient, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_BUFFERFLAGS_SILENT, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IsIconic, ShowWindow, SetForegroundWindow, SW_HIDE, SW_MINIMIZE,
    GWL_EXSTYLE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, SW_RESTORE,
    GetWindowLongW, SetWindowLongW,
};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, WAIT_OBJECT_0, WIN32_ERROR};
use windows::core::PCWSTR;

// Tray and Registry libs
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
use winreg::RegKey;
use tray_icon::{
    menu::{Menu, MenuItem, MenuEvent},
    TrayIconBuilder, TrayIconEvent,
};
use eframe::egui;


// Global ports and config
const DISCOVERY_PORT: u16 = 45670;
const CONTROL_PORT: u16 = 45671;
const CLIENT_AUDIO_PORT: u16 = 45672;
const BLOCK_MS: u64 = 5;
const AUDIO_SOCKET_REBIND_INTERVAL: Duration = Duration::from_secs(8);

// WAVEFORMAT Constants
const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

// Constants for GUID
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: windows::core::GUID = windows::core::GUID {
    data1: 0x00000003,
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
};
const KSDATAFORMAT_SUBTYPE_PCM: windows::core::GUID = windows::core::GUID {
    data1: 0x00000001,
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
};

const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

struct Client {
    addr: SocketAddrV4,
    seen: Instant,
    codec: u8,
    opus_bitrate_bps: i32,
}

#[derive(Clone)]
struct ClientEndpoint {
    addr: SocketAddrV4,
    codec: u8,
    opus_bitrate_bps: i32,
}

static CLIENTS: LazyLock<Mutex<Vec<Client>>> = LazyLock::new(|| Mutex::new(Vec::new()));
// Incremented only when the endpoint/codec snapshot used by the audio thread changes.
// Keepalive-only updates still refresh `seen`, but no longer force the real-time thread
// to take CLIENTS' mutex for every capture packet.
static CLIENTS_GENERATION: AtomicU32 = AtomicU32::new(1);
static RUNNING: AtomicBool = AtomicBool::new(true);
static SHOW_WINDOW_FLAG: AtomicBool = AtomicBool::new(false);
// eframe 0.26 on Windows busy-polls RedrawWindow when a repaint deadline expires
// while the native window is invisible. Store the context so tray/menu events can
// wake it only after making the window visible; hidden mode schedules no repaints.
static GUI_CONTEXT: OnceLock<egui::Context> = OnceLock::new();
// Tracks whether the GUI is visible so the native window watcher can use a fast
// cadence only while the user is interacting with it.
static GUI_VISIBLE: AtomicBool = AtomicBool::new(false);
// App-local transmit volume. WASAPI loopback can be independent of the Windows
// endpoint volume, so scale the shared PCM once before any codec encodes it.
// Keeping this as an atomic lets the GUI update it without locking the real-time
// capture thread or restarting the stream.
static OUTPUT_VOLUME_PERCENT: AtomicU32 = AtomicU32::new(100);
// Serialize native hide/show transitions. The minimize watcher and tray handlers run
// on different threads and must not restore and re-hide the same HWND out of order.
static WINDOW_STATE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

// Shareable audio information for GUI
static ACTIVE_DEVICE_NAME: LazyLock<RwLock<String>> = LazyLock::new(|| RwLock::new("Default Output".to_string()));
static ACTIVE_SAMPLE_RATE: LazyLock<Mutex<u32>> = LazyLock::new(|| Mutex::new(0));
// Cached primary IPv4 so the GUI thread never opens a socket per repaint frame.
static LOCAL_IP: LazyLock<RwLock<String>> = LazyLock::new(|| RwLock::new("127.0.0.1".to_string()));
// Signals the audio loop to restart capture when the default render device changes.
static DEVICE_CHANGED: AtomicBool = AtomicBool::new(false);
// Coalesce receiver recovery requests until the audio thread has data to send.
static AUDIO_SOCKET_REBIND_REQUESTED: AtomicBool = AtomicBool::new(false);

fn set_output_volume_percent(percent: u32) {
    OUTPUT_VOLUME_PERCENT.store(percent.min(200), Ordering::Relaxed);
}

fn get_output_volume_percent() -> u32 {
    OUTPUT_VOLUME_PERCENT.load(Ordering::Relaxed)
}

fn set_active_device_info(name: String, rate: u32) {
    if let Ok(mut lock) = ACTIVE_DEVICE_NAME.write() {
        *lock = name;
    }
    if let Ok(mut lock) = ACTIVE_SAMPLE_RATE.lock() {
        *lock = rate;
    }
}

fn get_active_device_name() -> String {
    ACTIVE_DEVICE_NAME.read().map(|l| l.clone()).unwrap_or_else(|_| "Default Output".to_string())
}

fn get_active_sample_rate() -> u32 {
    *ACTIVE_SAMPLE_RATE.lock().unwrap()
}

fn set_local_ip(ip: String) {
    if let Ok(mut lock) = LOCAL_IP.write() {
        *lock = ip;
    }
}

fn get_local_ip() -> String {
    LOCAL_IP.read().map(|l| l.clone()).unwrap_or_else(|_| "127.0.0.1".to_string())
}

// Registry Helper to check/set Startup Registry Run Key
fn is_autostart_enabled() -> bool {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok(key) = hkcu.open_subkey_with_flags(
        r"Software\Microsoft\Windows\CurrentVersion\Run",
        KEY_READ,
    ) {
        let val: String = key.get_value("SoundMirrorSender").unwrap_or_default();
        if let Ok(exe_path) = std::env::current_exe() {
            let path_str = exe_path.to_string_lossy().to_string();
            if val == path_str || val == format!("\"{}\" --minimized", path_str) {
                return true;
            }
        }
    }
    false
}

// Add an inbound UDP firewall allow-rule for this exe so the phone's SM_CONNECT /
// SM_PING reach us. Attempted once per user (recorded in the registry) to avoid
// nagging with a UAC prompt on every launch.
fn ensure_firewall_rule() {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key_path = r"Software\SoundMirror";
    if let Ok(key) = hkcu.open_subkey(key_path) {
        if key.get_value::<u32, _>("FirewallRuleAttempted").unwrap_or(0) == 1 {
            return;
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        let params = format!(
            "advfirewall firewall add rule name=\"SoundMirror Sender\" dir=in action=allow program=\"{}\" protocol=udp enable=yes profile=any",
            exe.to_string_lossy()
        );
        let verb: Vec<u16> = "runas\0".encode_utf16().collect();
        let file: Vec<u16> = "netsh\0".encode_utf16().collect();
        let params_w: Vec<u16> = format!("{}\0", params).encode_utf16().collect();
        unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(file.as_ptr()),
                PCWSTR(params_w.as_ptr()),
                PCWSTR::null(),
                SW_HIDE,
            );
        }
    }

    // Record the attempt regardless of whether the user accepted the UAC prompt.
    if let Ok((key, _)) = hkcu.create_subkey(key_path) {
        let _ = key.set_value("FirewallRuleAttempted", &1u32);
    }
}

fn set_autostart(enabled: bool) -> Result<(), std::io::Error> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu.open_subkey_with_flags(
        r"Software\Microsoft\Windows\CurrentVersion\Run",
        KEY_WRITE,
    )?;
    
    if enabled {
        if let Ok(exe_path) = std::env::current_exe() {
            let cmd = format!("\"{}\" --minimized", exe_path.to_string_lossy());
            key.set_value("SoundMirrorSender", &cmd)?;
        }
    } else {
        let _ = key.delete_value("SoundMirrorSender");
    }
    Ok(())
}

fn load_output_volume_percent() -> u32 {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    hkcu.open_subkey(r"Software\SoundMirror")
        .ok()
        .and_then(|key| key.get_value::<u32, _>("OutputVolumePercent").ok())
        .unwrap_or(100)
        .min(200)
}

fn save_output_volume_percent(percent: u32) {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok((key, _)) = hkcu.create_subkey(r"Software\SoundMirror") {
        let _ = key.set_value("OutputVolumePercent", &percent.min(200));
    }
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "SoundMirror-PC".to_string())
}

fn primary_ipv4() -> String {
    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("8.8.8.8:80").is_ok() {
            if let Ok(local_addr) = socket.local_addr() {
                return local_addr.ip().to_string();
            }
        }
    }
    "127.0.0.1".to_string()
}

fn default_render_name(device: &IMMDevice) -> String {
    unsafe {
        let Ok(props): Result<IPropertyStore, _> = device.OpenPropertyStore(STGM_READ) else {
            return "Default output".to_string();
        };
        if let Ok(mut value) = props.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) {
            let value_ptr = &value as *const PROPVARIANT as *const u8;
            let vt = *(value_ptr as *const u16);
            if vt == 31 { // VT_LPWSTR
                let pwsz_ptr = *(value_ptr.add(8) as *const *mut u16);
                if !pwsz_ptr.is_null() {
                    let mut len = 0;
                    while *pwsz_ptr.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(pwsz_ptr, len);
                    if let Ok(name) = String::from_utf16(slice) {
                        let _ = PropVariantClear(&mut value);
                        return name;
                    }
                }
            }
            let _ = PropVariantClear(&mut value);
        }
    }
    "Default output".to_string()
}

fn add_client(addr: SocketAddrV4, codec: u8, opus_bitrate_bps: i32) {
    let now = Instant::now();
    let codec_name = match codec {
        5 => "OPUS",
        6 => "FLAC",
        _ => "PCM16",
    };

    let mut clients = CLIENTS.lock().unwrap();
    let mut is_new = true;
    let mut codec_changed = false;
    let mut endpoint_changed = false;

    for client in clients.iter_mut() {
        if client.addr.ip() == addr.ip() {
            client.seen = now;
            endpoint_changed |= client.addr != addr;
            client.addr = addr;
            if client.codec != codec {
                codec_changed = true;
            }
            endpoint_changed |= client.codec != codec || client.opus_bitrate_bps != opus_bitrate_bps;
            client.codec = codec;
            client.opus_bitrate_bps = opus_bitrate_bps;
            is_new = false;
            break;
        }
    }

    if is_new {
        clients.push(Client { addr, seen: now, codec, opus_bitrate_bps });
        endpoint_changed = true;
        println!("Client [{}:{}] connected with codec: {}", addr.ip(), addr.port(), codec_name);
    } else if codec_changed {
        println!("Client [{}:{}] changed codec to: {}", addr.ip(), addr.port(), codec_name);
    }
    if endpoint_changed {
        CLIENTS_GENERATION.fetch_add(1, Ordering::Release);
    }
}

fn remove_client(ip: std::net::IpAddr) {
    let mut clients = CLIENTS.lock().unwrap();
    let old_len = clients.len();
    clients.retain(|client| std::net::IpAddr::V4(*client.addr.ip()) != ip);
    if clients.len() != old_len {
        CLIENTS_GENERATION.fetch_add(1, Ordering::Release);
        println!("Client [{}] disconnected", ip);
    }
}

fn refresh_clients_snapshot(snapshot: &mut Vec<ClientEndpoint>) -> u32 {
    let now = Instant::now();
    let mut clients = CLIENTS.lock().unwrap();
    // Keep a client registered for 30s of silence. When the phone's screen is off,
    // Wi-Fi power save can batch/stall its keepalives for several seconds; an 8s
    // prune would then drop the client mid-stream and force a slow re-announce
    // round-trip (~10s audible gap). 30s rides through those power-save windows so
    // playback resumes the instant the radio wakes, while still dropping a client
    // that has genuinely gone away within a reasonable time.
    let old_len = clients.len();
    clients.retain(|client| now.duration_since(client.seen).as_secs() <= 30);
    if clients.len() != old_len {
        CLIENTS_GENERATION.fetch_add(1, Ordering::Release);
    }
    snapshot.clear();
    snapshot.extend(clients.iter().map(|client| ClientEndpoint {
            addr: client.addr,
            codec: client.codec,
            opus_bitrate_bps: client.opus_bitrate_bps,
        }));
    // Capture the generation while CLIENTS is still locked. If add_client() changes
    // the list immediately after this function returns, its generation increment can
    // no longer be mistaken for the snapshot we just built; the audio loop will see
    // the mismatch on its next packet instead of waiting for 1 s housekeeping.
    CLIENTS_GENERATION.load(Ordering::Acquire)
}

fn clients_snapshot() -> Vec<ClientEndpoint> {
    let mut snapshot = Vec::new();
    refresh_clients_snapshot(&mut snapshot);
    snapshot
}

fn clamp_i16(value: f32) -> i16 {
    if value > 32767.0 {
        32767
    } else if value < -32768.0 {
        -32768
    } else {
        // Round to nearest rather than truncating toward zero. Truncation adds a
        // small DC-biased quantization error on every float sample; rounding halves
        // the quantization noise floor — free fidelity for the PCM16 path.
        value.round() as i16
    }
}

#[derive(Clone, Copy)]
pub struct VolumeLimiter {
    envelope: f32,
}

impl VolumeLimiter {
    pub const fn new() -> Self {
        Self { envelope: 1.0 }
    }

    pub fn apply(&mut self, pcm: &mut [u8], percent: u32) {
        let percent = percent.min(200);
        if percent == 100 {
            self.envelope = 1.0;
            return;
        }
        if percent == 0 {
            self.envelope = 1.0;
            pcm.fill(0);
            return;
        }

        let gain = percent as f32 / 100.0;

        if percent <= 100 {
            self.envelope = 1.0;
            for chunk in pcm.chunks_exact_mut(2) {
                let sample = i16::from_le_bytes([chunk[0], chunk[1]]) as f32;
                let scaled = (sample * gain).round() as i16;
                chunk.copy_from_slice(&scaled.to_le_bytes());
            }
            return;
        }

        // Boost mode (> 100%): apply dynamic peak limiting with soft-knee saturation
        // to prevent digital clipping / distortion when boosting volume.
        const CEILING: f32 = 32000.0;
        const RELEASE_COEFF: f32 = 0.0005; // ~40-50ms smooth recovery at 44.1/48kHz

        let mut chunks = pcm.chunks_exact_mut(4);
        for frame in chunks.by_ref() {
            let left = i16::from_le_bytes([frame[0], frame[1]]) as f32;
            let right = i16::from_le_bytes([frame[2], frame[3]]) as f32;

            let peak = left.abs().max(right.abs()) * gain;

            if peak * self.envelope > CEILING {
                // Instant attack: clamp gain immediately so peak never clips
                self.envelope = CEILING / peak;
            } else {
                // Smooth exponential release toward unity
                self.envelope = (self.envelope + (1.0 - self.envelope) * RELEASE_COEFF).min(1.0);
            }

            let effective_gain = gain * self.envelope;
            let out_left = soft_knee_clip(left * effective_gain);
            let out_right = soft_knee_clip(right * effective_gain);

            frame[0..2].copy_from_slice(&out_left.to_le_bytes());
            frame[2..4].copy_from_slice(&out_right.to_le_bytes());
        }

        let rem = chunks.into_remainder();
        if rem.len() >= 2 {
            let s = i16::from_le_bytes([rem[0], rem[1]]) as f32;
            let out = soft_knee_clip(s * gain * self.envelope);
            rem[0..2].copy_from_slice(&out.to_le_bytes());
        }
    }
}

#[inline]
fn soft_knee_clip(sample: f32) -> i16 {
    const THRESHOLD: f32 = 29000.0;
    const MARGIN: f32 = 32767.0 - THRESHOLD; // 3767.0
    let abs_val = sample.abs();
    if abs_val <= THRESHOLD {
        clamp_i16(sample)
    } else {
        let excess = abs_val - THRESHOLD;
        let compressed = THRESHOLD + MARGIN * (excess / (MARGIN + excess));
        let final_val = if sample < 0.0 { -compressed } else { compressed };
        clamp_i16(final_val)
    }
}

#[cfg(test)]
fn apply_output_volume(pcm: &mut [u8], percent: u32) {
    VolumeLimiter::new().apply(pcm, percent);
}

#[cfg(test)]
mod tests {
    use super::{
        apply_output_volume, convert_to_stereo_i16, encode_flac, send_lossless_frame,
        send_pcm_packets, CaptureFormat, KSDATAFORMAT_SUBTYPE_PCM, WAVEFORMATEX,
        WAVEFORMATEXTENSIBLE, WAVE_FORMAT_EXTENSIBLE, WAVE_FORMAT_IEEE_FLOAT,
    };
    use windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE_0;

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|sample| sample.to_le_bytes()).collect()
    }

    fn samples(pcm: &[u8]) -> Vec<i16> {
        pcm.chunks_exact(2)
            .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
            .collect()
    }

    #[test]
    fn extensible_pcm_preserves_the_high_bits_of_each_channel() {
        for (container_bits, valid_bits, stereo) in [
            (32, 24, vec![0x00, 0xab, 0x34, 0x12, 0x00, 0xcd, 0xdc, 0xfe]),
            (32, 16, vec![0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0xdc, 0xfe]),
            (24, 20, vec![0xa0, 0x34, 0x12, 0xc0, 0xdc, 0xfe]),
            (24, 24, vec![0xab, 0x34, 0x12, 0xcd, 0xdc, 0xfe]),
            (16, 16, vec![0x34, 0x12, 0xdc, 0xfe]),
        ] {
            let ext = WAVEFORMATEXTENSIBLE {
                Format: WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_EXTENSIBLE,
                    nChannels: 2,
                    nBlockAlign: stereo.len() as u16,
                    wBitsPerSample: container_bits,
                    cbSize: 22,
                    ..Default::default()
                },
                Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: valid_bits },
                SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
                ..Default::default()
            };
            let fmt = unsafe { CaptureFormat::from_wave_format(std::ptr::addr_of!(ext).cast()) };
            let mut out = Vec::new();
            convert_to_stereo_i16(&stereo, 1, &fmt, &mut out);
            assert_eq!(samples(&out), [0x1234, -292], "{valid_bits} in {container_bits}");
        }
    }

    #[test]
    fn mono_float_capture_still_duplicates_each_frame_to_stereo() {
        let wave = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: 1,
            nBlockAlign: 4,
            wBitsPerSample: 32,
            ..Default::default()
        };
        let fmt = unsafe { CaptureFormat::from_wave_format(&wave) };
        let input = [1.0_f32, -1.0].map(f32::to_le_bytes).concat();
        let mut out = Vec::new();
        convert_to_stereo_i16(&input, 2, &fmt, &mut out);
        assert_eq!(samples(&out), [32767, 32767, -32767, -32767]);
    }

    #[test]
    fn pcm_fallback_splits_whole_stereo_frames_at_the_capture_rate() {
        for rate in [44_100, 96_000] {
            let frames = rate as usize / 100;
            let input: Vec<u8> = (0..frames * 4).map(|i| i as u8).collect();
            let mut restored = Vec::new();
            let mut seq = u32::MAX;
            let mut expected_seq = seq;
            send_pcm_packets(&mut seq, rate, &input, &mut Vec::new(), |packet| {
                assert!(packet.len() <= 1400);
                assert_eq!(packet[4], 0);
                assert_eq!(&packet[5..9], &expected_seq.to_be_bytes());
                assert_eq!(&packet[9..13], &rate.to_be_bytes());
                assert_eq!(packet[13], 2);
                let frames = u16::from_be_bytes(packet[14..16].try_into().unwrap());
                assert_eq!(packet.len() - 28, usize::from(frames) * 4);
                restored.extend_from_slice(&packet[28..]);
                expected_seq = expected_seq.wrapping_add(1);
            });
            assert_eq!(seq, expected_seq);
            assert_eq!(restored, input);
        }
    }

    #[test]
    fn output_volume_scales_without_harsh_clipping() {
        let mut half = pcm(&[20_000, -20_000]);
        apply_output_volume(&mut half, 50);
        assert_eq!(samples(&half), vec![10_000, -10_000]);

        let mut boosted = pcm(&[20_000, -20_000]);
        apply_output_volume(&mut boosted, 200);
        let s = samples(&boosted);
        // Under 200% boost, the limiter and soft-knee smoothly compress without reaching hard clip ceiling (32767)
        assert!(s[0] > 20_000 && s[0] < 32767);
        assert!(s[1] < -20_000 && s[1] > -32768);
        assert_eq!(s[0], -s[1]);
    }

    #[test]
    fn output_volume_handles_mute_and_unity() {
        let original = pcm(&[12_345, -23_456]);

        let mut unity = original.clone();
        apply_output_volume(&mut unity, 100);
        assert_eq!(unity, original);

        let mut muted = original;
        apply_output_volume(&mut muted, 0);
        assert_eq!(samples(&muted), vec![0, 0]);
    }

    #[test]
    fn incompressible_flac_is_sent_losslessly_without_ip_fragmentation() {
        let mut seed = 12345u32;
        let frame: Vec<i16> = (0..960).map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) as i16
        }).collect();
        let mut sink = flacenc::bitsink::ByteSink::new();
        let encoded = encode_flac(&frame, 480, 48000, &mut Vec::new(), &mut sink).unwrap();
        assert!(encoded.len() + 28 > 1400);
        for encoded in [Some(encoded), None] {
            let mut seq = u32::MAX;
            let mut packets = Vec::new();
            send_lossless_frame(&mut seq, 48000, &frame, encoded,
                &mut Vec::new(), &mut Vec::new(), |packet| packets.push(packet.to_vec()));
            assert_eq!(packets.len(), 2);
            assert_eq!(seq, 1);
            let mut restored = Vec::new();
            for (index, packet) in packets.iter().enumerate() {
                assert!(packet.len() <= 1400);
                assert_eq!(packet[4], 0); // PCM is also lossless.
                assert_eq!(u32::from_be_bytes(packet[5..9].try_into().unwrap()),
                    u32::MAX.wrapping_add(index as u32));
                let frames = u16::from_be_bytes(packet[14..16].try_into().unwrap()) as usize;
                assert_eq!(packet.len() - 28, frames * 4);
                restored.extend(samples(&packet[28..]));
            }
            assert_eq!(restored, frame);
        }
    }

    #[test]
    fn fitting_flac_payload_keeps_its_original_encoding() {
        let frame = vec![0i16; 960];
        let encoded = vec![0u8; 1400 - 28];
        let mut seq = 8;
        let mut packets = Vec::new();
        send_lossless_frame(&mut seq, 48000, &frame, Some(&encoded),
            &mut Vec::new(), &mut Vec::new(), |packet| packets.push(packet.to_vec()));
        assert_eq!(seq, 9);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0][4], 6);
        assert_eq!(&packets[0][28..], encoded.as_slice());
        assert_eq!(packets[0].len(), 1400);
    }
}

struct CaptureFormat {
    tag: u16,
    channels: u16,
    block_align: usize,
    bytes_per_sample: usize,
}

impl CaptureFormat {
    // The pointer from IAudioClient::GetMixFormat points to the full variable-length
    // descriptor, including the extension when cbSize says it is present.
    unsafe fn from_wave_format(ptr: *const WAVEFORMATEX) -> Self {
        let fmt = unsafe { *ptr };
        let mut tag = fmt.wFormatTag;
        let extension_size = std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
            - std::mem::size_of::<WAVEFORMATEX>();
        if tag == WAVE_FORMAT_EXTENSIBLE && usize::from(fmt.cbSize) >= extension_size {
            let sub_format = unsafe { (*ptr.cast::<WAVEFORMATEXTENSIBLE>()).SubFormat };
            if sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                tag = WAVE_FORMAT_IEEE_FLOAT;
            } else if sub_format == KSDATAFORMAT_SUBTYPE_PCM {
                tag = WAVE_FORMAT_PCM;
            }
        }
        Self {
            tag,
            channels: fmt.nChannels,
            block_align: usize::from(fmt.nBlockAlign),
            bytes_per_sample: usize::from(fmt.wBitsPerSample) / 8,
        }
    }

    fn sample_i16(&self, bytes: &[u8]) -> i16 {
        match (self.tag, bytes) {
            // PCM valid bits are left-aligned in their container. The two most
            // significant bytes give PCM16 for packed and padded samples alike.
            (WAVE_FORMAT_PCM, [lo, hi] | [_, lo, hi] | [_, _, lo, hi]) =>
                i16::from_le_bytes([*lo, *hi]),
            (WAVE_FORMAT_PCM, [value]) => (i16::from(*value) - 128) << 8,
            (WAVE_FORMAT_IEEE_FLOAT, [a, b, c, d]) =>
                clamp_i16(f32::from_le_bytes([*a, *b, *c, *d]) * 32767.0),
            _ => 0,
        }
    }
}

fn convert_to_stereo_i16(data: &[u8], frames: u32, fmt: &CaptureFormat, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(frames as usize * 4);
    for frame in 0..frames as usize {
        for ch in 0..2 {
            let src_ch = if fmt.channels == 1 { 0 } else { ch };
            let offset = frame * fmt.block_align + src_ch * fmt.bytes_per_sample;
            let sample = data.get(offset..offset + fmt.bytes_per_sample)
                .map_or(0, |bytes| fmt.sample_i16(bytes));
            out.extend_from_slice(&sample.to_le_bytes());
        }
    }
}

// Per-client Opus encoder. Opus needs fixed frame sizes, so we accumulate the
// variable-length WASAPI buffers into 10 ms frames before encoding. Each client
// keeps its own encoder and sequence counter (the stream is stateful).
const DEFAULT_OPUS_BITRATE: i32 = 160_000;
struct OpusClientState {
    encoder: Option<OpusEncoder>,
    bitrate_bps: i32,
    accum: VecDeque<i16>,
    frame: Vec<i16>,
    frame_total_samples: usize, // samples-per-channel * 2 channels per Opus frame
    frame_per_channel: u16,     // samples per channel (also the packet's `frames`)
}

impl OpusClientState {
    fn new(sample_rate: u32, bitrate_bps: i32) -> Self {
        let encoder = SampleRate::try_from(sample_rate as i32).ok().and_then(|sr| {
            let mut enc = OpusEncoder::new(sr, Channels::Stereo, Application::Audio).ok()?;
            let _ = enc.set_bitrate(Bitrate::BitsPerSecond(bitrate_bps));
            // Complexity 7 preserves the same bitrate/FEC/10 ms framing while leaving
            // substantially more deadline headroom on the real-time capture thread.
            let _ = enc.set_complexity(7);
            let _ = enc.set_inband_fec(true);
            let _ = enc.set_packet_loss_perc(8);
            Some(enc)
        });
        let frame_per_channel = (sample_rate / 100) as u16; // 10 ms frame
        OpusClientState {
            encoder,
            bitrate_bps,
            accum: VecDeque::new(),
            frame: Vec::with_capacity(frame_per_channel as usize * 2),
            frame_total_samples: frame_per_channel as usize * 2,
            frame_per_channel,
        }
    }

    fn update_bitrate(&mut self, bitrate_bps: i32) {
        if self.bitrate_bps == bitrate_bps {
            return;
        }
        if let Some(encoder) = self.encoder.as_mut() {
            let _ = encoder.set_bitrate(Bitrate::BitsPerSecond(bitrate_bps));
        }
        self.bitrate_bps = bitrate_bps;
    }
}

fn pcm_bytes_to_i16(pcm: &[u8], out: &mut Vec<i16>) {
    out.clear();
    out.reserve(pcm.len() / 2);
    out.extend(
        pcm.chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]])),
    );
}

// Per-client FLAC state. FLAC is lossless: identical quality to PCM16 at roughly half
// the bitrate. Like Opus we accumulate into fixed 10 ms blocks, but each block is
// encoded as a *complete, self-contained FLAC stream* (header + one frame) so a lost
// UDP packet never corrupts the others — the receiver decodes each packet on its own.
struct FlacClientState {
    accum: VecDeque<i16>,
    frame: Vec<i16>,
    frame_total_samples: usize, // samples-per-channel * 2 channels
    frame_per_channel: u16,     // samples per channel (also the packet's `frames`)
}

impl FlacClientState {
    fn new(sample_rate: u32) -> Self {
        let frame_per_channel = (sample_rate / 100) as u16; // 10 ms block
        FlacClientState {
            accum: VecDeque::new(),
            frame: Vec::with_capacity(frame_per_channel as usize * 2),
            frame_total_samples: frame_per_channel as usize * 2,
            frame_per_channel,
        }
    }
}

// FLAC encoder config, built once. The crate's default is pathological for our tiny
// 10 ms blocks: it spawns a thread pool per block (multithread=true) and uses an LPC
// order whose search path is ~50× slower, costing ~3 ms/block on the real-time capture
// thread — enough to overrun the 5 ms WASAPI buffer and crackle. Single-threaded with
// LPC order 8 encodes the same block in ~60 µs at identical compression.
static FLAC_CONFIG: LazyLock<flacenc::error::Verified<flacenc::config::Encoder>> = LazyLock::new(|| {
    use flacenc::error::Verify;
    let mut c = flacenc::config::Encoder::default();
    c.multithread = false;
    c.subframe_coding.qlpc.lpc_order = 8;
    c.into_verified().expect("flac config")
});

// Encode one interleaved stereo i16 block as a standalone FLAC stream.
fn encode_flac<'a>(
    frame_i16: &[i16],
    frames_per_channel: usize,
    sample_rate: u32,
    s32: &mut Vec<i32>,
    sink: &'a mut flacenc::bitsink::ByteSink,
) -> Option<&'a [u8]> {
    use flacenc::component::BitRepr;
    s32.clear();
    s32.extend(frame_i16.iter().map(|&x| x as i32));
    let source = flacenc::source::MemSource::from_samples(s32.as_slice(), 2, 16, sample_rate as usize);
    let stream = flacenc::encode_with_fixed_block_size(&FLAC_CONFIG, source, frames_per_channel).ok()?;
    sink.clear();
    stream.write(sink).ok()?;
    Some(sink.as_slice())
}

fn build_packet(seq: u32, sample_rate: u32, frames: u16, codec: u8, payload: &[u8], packet: &mut Vec<u8>) {
    packet.clear();
    packet.reserve(28 + payload.len());
    packet.extend_from_slice(b"SMA2");
    packet.push(codec);
    packet.extend_from_slice(&seq.to_be_bytes());
    packet.extend_from_slice(&sample_rate.to_be_bytes());
    packet.push(2);
    packet.extend_from_slice(&frames.to_be_bytes());
    packet.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    
    let now_ns = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    packet.extend_from_slice(&now_ns.to_be_bytes());
    
    packet.extend_from_slice(payload);
}

fn send_pcm_packets(
    seq: &mut u32,
    sample_rate: u32,
    pcm: &[u8],
    packet: &mut Vec<u8>,
    mut send: impl FnMut(&[u8]),
) {
    for chunk in pcm.chunks(320 * 4) {
        build_packet(*seq, sample_rate, (chunk.len() / 4) as u16, 0, chunk, packet);
        send(packet);
        *seq = seq.wrapping_add(1);
    }
}

// Keep each UDP payload comfortably below a normal 1500-byte LAN MTU. Dense
// audio can make a 10 ms FLAC block larger than the MTU. Lossless PCM chunks
// avoid fragmentation without codec negotiation or dropping any samples.
fn send_lossless_frame(
    seq: &mut u32,
    sample_rate: u32,
    frame: &[i16],
    encoded: Option<&[u8]>,
    packet: &mut Vec<u8>,
    pcm: &mut Vec<u8>,
    mut send: impl FnMut(&[u8]),
) {
    if let Some(encoded) = encoded.filter(|data| data.len() + 28 <= 1400) {
        build_packet(*seq, sample_rate, (frame.len() / 2) as u16, 6, encoded, packet);
        send(packet);
        *seq = seq.wrapping_add(1);
    } else {
        pcm.clear();
        pcm.extend(frame.iter().flat_map(|sample| sample.to_le_bytes()));
        send_pcm_packets(seq, sample_rate, pcm, packet, send);
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct BeaconPayload {
    name: String,
    ip: String,
    control_port: u16,
    audio_port: u16,
    sample_rate: u32,
    channels: u16,
    protocol: u32,
}

// Build the "SM_BEACON {json}" advertisement, or None until capture has a rate.
fn build_beacon_message() -> Option<String> {
    let sample_rate = get_active_sample_rate();
    if sample_rate == 0 {
        return None;
    }
    let payload = BeaconPayload {
        name: hostname(),
        ip: get_local_ip(),
        control_port: CONTROL_PORT,
        audio_port: CLIENT_AUDIO_PORT,
        sample_rate,
        channels: 2,
        protocol: 1,
    };
    serde_json::to_string(&payload)
        .ok()
        .map(|json_str| format!("SM_BEACON {}", json_str))
}

fn beacon_loop() {
    let socket = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Beacon socket bind failed: {}", e);
            return;
        }
    };
    if let Err(e) = socket.set_broadcast(true) {
        eprintln!("Beacon set_broadcast failed: {}", e);
        return;
    }

    let limited_broadcast = format!("255.255.255.255:{}", DISCOVERY_PORT);

    while RUNNING.load(Ordering::Relaxed) {
        // Read ip/sample rate live so the beacon stays correct across device or
        // network changes. Skip until the capture loop has reported a real rate.
        if let Some(msg) = build_beacon_message() {
            // Limited broadcast plus the /24 subnet-directed broadcast: some
            // Wi-Fi APs drop 255.255.255.255 but forward the directed form,
            // so sending both maximises the chance the phone sees us.
            let _ = socket.send_to(msg.as_bytes(), &limited_broadcast);
            if let Some(directed) = directed_broadcast_v24(&get_local_ip()) {
                let _ = socket.send_to(msg.as_bytes(), format!("{}:{}", directed, DISCOVERY_PORT));
            }
        }

        thread::sleep(Duration::from_secs(1));
    }
}

// Derive the /24 subnet-directed broadcast address from an IPv4 string,
// e.g. "192.168.31.184" -> "192.168.31.255".
fn directed_broadcast_v24(ip: &str) -> Option<String> {
    let octets: Vec<&str> = ip.split('.').collect();
    if octets.len() != 4 || octets[0] == "127" {
        return None;
    }
    if octets.iter().any(|o| o.parse::<u8>().is_err()) {
        return None;
    }
    Some(format!("{}.{}.{}.255", octets[0], octets[1], octets[2]))
}

// Polls the default render endpoint id and flags the capture loop to restart
// when the user switches their default output device (headphones, HDMI, etc).
fn device_monitor_loop() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let enumerator: IMMDeviceEnumerator = match unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    } {
        Ok(e) => e,
        Err(e) => {
            eprintln!("Device monitor: enumerator failed: {:?}", e);
            return;
        }
    };

    let mut last_id: Option<String> = None;
    while RUNNING.load(Ordering::Relaxed) {
        if let Ok(device) = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) } {
            if let Ok(pwstr) = unsafe { device.GetId() } {
                let id = unsafe { pwstr.to_string() }.unwrap_or_default();
                unsafe {
                    windows::Win32::System::Com::CoTaskMemFree(Some(pwstr.0 as *const std::ffi::c_void));
                }
                match &last_id {
                    Some(prev) if prev != &id => {
                        DEVICE_CHANGED.store(true, Ordering::Relaxed);
                        last_id = Some(id);
                    }
                    None => last_id = Some(id),
                    _ => {}
                }
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
}

fn parse_codec(text: &str) -> u8 {
    if text.contains("FLAC") {
        6
    } else if text.contains("OPUS") {
        5
    } else {
        0
    }
}

#[derive(serde::Deserialize)]
struct ConnectPayload {
    #[serde(rename = "opusBitrate")]
    opus_bitrate_kbps: Option<i32>,
    #[serde(default, rename = "recoverAudio")]
    recover_audio: bool,
}

fn control_loop() {
    let socket = match UdpSocket::bind(format!("0.0.0.0:{}", CONTROL_PORT)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Control socket bind failed: {}", e);
            return;
        }
    };
    
    if let Err(e) = socket.set_read_timeout(Some(Duration::from_millis(500))) {
        eprintln!("Control socket set_read_timeout failed: {}", e);
        return;
    }
    
    let mut buffer = [0u8; 512];
    
    while RUNNING.load(Ordering::Relaxed) {
        match socket.recv_from(&mut buffer) {
            Ok((n, from)) => {
                if let Ok(text) = std::str::from_utf8(&buffer[..n]) {
                    if text == "SM_SHOW_GUI" && from.ip().is_loopback() {
                        request_gui_show();
                    } else if text == "SM_DISCONNECT" {
                        remove_client(from.ip());
                    } else if text.starts_with("SM_CONNECT") {
                        let ip = from.ip();
                        let client_addr = SocketAddrV4::new(
                            match ip {
                                std::net::IpAddr::V4(ipv4) => ipv4,
                                _ => continue,
                            },
                            CLIENT_AUDIO_PORT,
                        );
                        let codec = parse_codec(text);
                        let payload = text.strip_prefix("SM_CONNECT ")
                            .and_then(|json| serde_json::from_str::<ConnectPayload>(json).ok());
                        let opus_bitrate_bps = payload.as_ref().and_then(|p| p.opus_bitrate_kbps)
                            .unwrap_or(DEFAULT_OPUS_BITRATE / 1000).clamp(128, 160) * 1000;
                        add_client(client_addr, codec, opus_bitrate_bps);
                        if payload.is_some_and(|p| p.recover_audio) {
                            AUDIO_SOCKET_REBIND_REQUESTED.store(true, Ordering::Release);
                        }
                    } else if text.starts_with("SM_PING") {
                        let pong = text.replace("SM_PING", "SM_PONG");
                        let _ = socket.send_to(pong.as_bytes(), from);
                    } else if text.starts_with("SM_DISCOVER") {
                        // Active discovery: reply with a unicast beacon to the phone's
                        // discovery port. Unicast survives Wi-Fi broadcast filtering,
                        // so the PC stays visible even when periodic beacons are dropped.
                        if let Some(msg) = build_beacon_message() {
                            let reply_addr = std::net::SocketAddr::new(from.ip(), DISCOVERY_PORT);
                            let _ = socket.send_to(msg.as_bytes(), reply_addr);
                        }
                    }
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
                // Timeout is normal
            }
            Err(e) => {
                eprintln!("Control recv_from error: {}", e);
            }
        }
    }
}

fn run_audio(client_seqs: &mut HashMap<SocketAddrV4, u32>) -> Result<(), Box<dyn std::error::Error>> {
    unsafe {
        // May return S_FALSE if COM is already initialised on this thread (restart case).
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?
    };
    
    let device = unsafe {
        enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?
    };
    
    let device_name = default_render_name(&device);
    
    let audio_client: IAudioClient = unsafe {
        device.Activate(CLSCTX_ALL, None)?
    };
    
    let mix_format_ptr = unsafe { audio_client.GetMixFormat()? };
    let mix_format = unsafe { &*mix_format_ptr };
    let capture_format = unsafe { CaptureFormat::from_wave_format(mix_format_ptr) };
    
    let sample_rate = mix_format.nSamplesPerSec;
    set_active_device_info(device_name.clone(), sample_rate);
    
    let buffer_duration = BLOCK_MS as i64 * 10000;
    let capture_event = unsafe { CreateEventW(None, false, false, PCWSTR::null())? };
    
    unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            buffer_duration,
            0,
            mix_format_ptr,
            None,
        )?;
        audio_client.SetEventHandle(capture_event)?;
    }
    
    let capture_client: IAudioCaptureClient = unsafe {
        audio_client.GetService()?
    };
    
    let ip = primary_ipv4();
    set_local_ip(ip.clone());

    let mut out_socket = UdpSocket::bind("0.0.0.0:0")?;
    let mut next_audio_socket_rebind = Instant::now();
    
    println!("SoundMirror Rust sender");
    println!("Primary IPv4: {}", ip);
    println!("Capture: WASAPI loopback, {}, {} Hz -> PCM16 stereo", device_name, sample_rate);
    
    unsafe {
        audio_client.Start()?;
    }
    
    // Elevate current streaming thread priority to Time Critical
    unsafe {
        let thread = GetCurrentThread();
        let _ = SetThreadPriority(thread, THREAD_PRIORITY_HIGHEST);
    }
    
    let mut opus_states: HashMap<SocketAddrV4, OpusClientState> = HashMap::new();
    let mut flac_states: HashMap<SocketAddrV4, FlacClientState> = HashMap::new();
    // Sequence numbers belong to the long-lived streaming thread, not this capture
    // instance. Endpoint recovery must not reset an active receiver's sequence.
    let mut opus_out = [0u8; 4000];
    let mut pcm_data = Vec::new();
    let mut pcm_i16 = Vec::new();
    let mut packet_scratch = Vec::with_capacity(4096);
    let mut flac_samples = Vec::with_capacity((sample_rate / 100) as usize * 2);
    let mut flac_bitstream = flacenc::bitsink::ByteSink::new();
    let mut flac_fallback_pcm = Vec::new();
    let mut volume_limiter = VolumeLimiter::new();
    let mut active_clients = Vec::with_capacity(4);
    let mut clients_generation = refresh_clients_snapshot(&mut active_clients);
    let mut last_clients_refresh = Instant::now();
    // Counts consecutive capture-client errors. If the default endpoint's format
    // changes or the device is invalidated (e.g. an app starts audio at a different
    // rate, spatial sound toggles, a USB/BT device connects), the loopback client
    // dies and stops firing events — Windows keeps playing but we'd silently stall.
    // We detect this by polling GetNextPacketSize even on event timeouts, and
    // restart capture so the phone recovers in ~1s instead of cutting out.
    let mut capture_errors = 0u32;

    while RUNNING.load(Ordering::Relaxed) {
        if DEVICE_CHANGED.swap(false, Ordering::Relaxed) {
            println!("Default audio device changed — restarting capture");
            break;
        }
        let wait_result = unsafe { WaitForSingleObject(capture_event, 200) };

        unsafe {
            // Poll regardless of whether the event fired — Ok(0) means the device is
            // alive but silent; an Err means the client is dead and must be rebuilt.
            let mut packet_size = match capture_client.GetNextPacketSize() {
                Ok(size) => {
                    capture_errors = 0;
                    size
                }
                Err(e) => {
                    capture_errors += 1;
                    if capture_errors >= 5 {
                        eprintln!("Capture client invalidated ({:?}); restarting capture", e);
                        break;
                    }
                    continue;
                }
            };
            // No event and nothing pending: genuinely idle/silent, just wait again.
            if wait_result != WAIT_OBJECT_0 && packet_size == 0 {
                continue;
            }

            while packet_size > 0 {
                let mut data_ptr = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                
                if capture_client.GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None).is_ok() {
                    // Refresh immediately on endpoint/codec changes and otherwise once
                    // per second for exact timeout pruning. In the steady state this is
                    // just an atomic load rather than a mutex acquisition per packet.
                    let current_generation = CLIENTS_GENERATION.load(Ordering::Acquire);
                    let snapshot_refreshed = current_generation != clients_generation
                        || last_clients_refresh.elapsed() >= Duration::from_secs(1);
                    if snapshot_refreshed {
                        clients_generation = refresh_clients_snapshot(&mut active_clients);
                        last_clients_refresh = Instant::now();

                        // Encoder cleanup follows client snapshot housekeeping instead
                        // of scanning every map on every 5 ms capture packet.
                        opus_states.retain(|addr, _| {
                            active_clients.iter().any(|c| &c.addr == addr && c.codec == 5)
                        });
                        flac_states.retain(|addr, _| {
                            active_clients.iter().any(|c| &c.addr == addr && c.codec == 6)
                        });
                        client_seqs.retain(|addr, _| active_clients.iter().any(|c| &c.addr == addr));
                    }

                    if !active_clients.is_empty() {
                        if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 {
                            pcm_data.clear();
                            pcm_data.resize(frames as usize * 4, 0);
                        } else {
                            let data_len = frames as usize * mix_format.nBlockAlign as usize;
                            let raw_slice = std::slice::from_raw_parts(data_ptr, data_len);
                            convert_to_stereo_i16(raw_slice, frames, &capture_format, &mut pcm_data);
                        }

                        // Apply one shared gain stage before codec-specific work so
                        // PCM, Opus and FLAC all sound equally loud.
                        volume_limiter.apply(&mut pcm_data, get_output_volume_percent());
                    }

                    let _ = capture_client.ReleaseBuffer(frames);

                    let clients = &active_clients;

                    if !clients.is_empty() {
                    if AUDIO_SOCKET_REBIND_REQUESTED.load(Ordering::Relaxed)
                        && Instant::now() >= next_audio_socket_rebind
                        && AUDIO_SOCKET_REBIND_REQUESTED.swap(false, Ordering::AcqRel)
                    {
                        next_audio_socket_rebind = Instant::now() + AUDIO_SOCKET_REBIND_INTERVAL;
                        // Bind before dropping the old socket so Windows allocates a
                        // different source port. Capture, encoders and sequences carry on.
                        match UdpSocket::bind("0.0.0.0:0") {
                            Ok(socket) => {
                                println!("Audio UDP socket refreshed: {:?} -> {:?}",
                                    out_socket.local_addr(), socket.local_addr());
                                out_socket = socket;
                            }
                            Err(err) => eprintln!("Audio UDP socket refresh failed: {err}"),
                        }
                    }

                    // Split raw PCM into datagrams below the Ethernet MTU.
                    for client in clients.iter().filter(|c| c.codec == 0) {
                        let seq = client_seqs.entry(client.addr).or_insert(0);
                        send_pcm_packets(seq, sample_rate, &pcm_data, &mut packet_scratch,
                            |packet| { let _ = out_socket.send_to(packet, client.addr); });
                    }

                    // Opus clients: accumulate into fixed 10 ms frames, encode, send.
                    let has_opus = clients.iter().any(|c| c.codec == 5);
                    let has_flac = clients.iter().any(|c| c.codec == 6);
                    // Opus and FLAC consume the same interleaved samples. Convert once
                    // into a reusable scratch vector even when both codecs are active.
                    if has_opus || has_flac {
                        pcm_bytes_to_i16(&pcm_data, &mut pcm_i16);
                    }
                    if has_opus {
                        for client in clients.iter().filter(|c| c.codec == 5) {
                            let state = opus_states
                                .entry(client.addr)
                                .or_insert_with(|| OpusClientState::new(sample_rate, client.opus_bitrate_bps));
                            state.update_bitrate(client.opus_bitrate_bps);
                            let client_seq = client_seqs.entry(client.addr).or_insert(0);
                            match state.encoder.as_ref() {
                                Some(enc) => {
                                    state.accum.extend(pcm_i16.iter().copied());
                                    while state.accum.len() >= state.frame_total_samples {
                                        state.frame.clear();
                                        state.frame.extend(state.accum.drain(0..state.frame_total_samples));
                                        if let Ok(n) = enc.encode(&state.frame, &mut opus_out) {
                                            build_packet(
                                                *client_seq,
                                                sample_rate,
                                                state.frame_per_channel,
                                                5,
                                                &opus_out[..n],
                                                &mut packet_scratch,
                                            );
                                            let _ = out_socket.send_to(&packet_scratch, client.addr);
                                            *client_seq = client_seq.wrapping_add(1);
                                        }
                                    }
                                }
                                None => {
                                    // Capture rate not supported by Opus — fall back to PCM16.
                                    send_pcm_packets(client_seq, sample_rate, &pcm_data, &mut packet_scratch,
                                        |packet| { let _ = out_socket.send_to(packet, client.addr); });
                                }
                            }
                        }
                    }

                    // FLAC clients: accumulate into fixed 10 ms blocks, encode each as a
                    // standalone lossless stream, send. Falls back to PCM16 if a block
                    // fails to encode (so audio never drops out).
                    if has_flac {
                        for client in clients.iter().filter(|c| c.codec == 6) {
                            let state = flac_states
                                .entry(client.addr)
                                .or_insert_with(|| FlacClientState::new(sample_rate));
                            let client_seq = client_seqs.entry(client.addr).or_insert(0);
                            state.accum.extend(pcm_i16.iter().copied());
                            while state.accum.len() >= state.frame_total_samples {
                                state.frame.clear();
                                state.frame.extend(state.accum.drain(0..state.frame_total_samples));
                                let encoded = encode_flac(&state.frame, state.frame_per_channel as usize,
                                    sample_rate, &mut flac_samples, &mut flac_bitstream);
                                send_lossless_frame(client_seq, sample_rate, &state.frame,
                                    encoded, &mut packet_scratch, &mut flac_fallback_pcm,
                                    |packet| { let _ = out_socket.send_to(packet, client.addr); });
                            }
                        }
                    }

                    }
                } else {
                    // Couldn't acquire the capture buffer — stop spinning and let the
                    // outer loop re-poll (and restart if the client is truly dead).
                    break;
                }

                let next_result = capture_client.GetNextPacketSize();
                packet_size = match next_result {
                    Ok(size) => size,
                    Err(_) => break,
                };
            }
        }
    }
    
    unsafe {
        let _ = audio_client.Stop();
        let _ = CloseHandle(capture_event);
        windows::Win32::System::Com::CoTaskMemFree(Some(mix_format_ptr as *const std::ffi::c_void));
    }

    Ok(())
}

// Native Win32 window management for reliable tray hide/show
fn native_minimize_to_tray() {
    let _window_state_guard = WINDOW_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let title: Vec<u16> = "SoundMirror PC Sender\0".encode_utf16().collect();
    unsafe {
        let hwnd = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr()));
        if hwnd.0 != 0 {
            // Remove from taskbar (WS_EX_TOOLWINDOW style hides taskbar icon)
            let mut style = GetWindowLongW(hwnd, GWL_EXSTYLE);
            style &= !(WS_EX_APPWINDOW.0 as i32);
            style |= WS_EX_TOOLWINDOW.0 as i32;
            let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, style);

            // First minimize so eframe 0.26 excludes this viewport from redraw
            // scheduling, then hide the still-iconic native window. A minimized
            // TOOLWINDOW without a taskbar button otherwise appears as a tiny title bar
            // at the bottom-left of the desktop. Keeping it iconic while hidden avoids
            // both that artifact and the invisible-window RedrawWindow busy loop.
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn native_hide_if_minimized() {
    let _window_state_guard = WINDOW_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let title: Vec<u16> = "SoundMirror PC Sender\0".encode_utf16().collect();
    unsafe {
        let hwnd = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr()));
        if hwnd.0 != 0 && IsIconic(hwnd).as_bool() {
            let mut style = GetWindowLongW(hwnd, GWL_EXSTYLE);
            style &= !(WS_EX_APPWINDOW.0 as i32);
            style |= WS_EX_TOOLWINDOW.0 as i32;
            let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, style);
            GUI_VISIBLE.store(false, Ordering::Release);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn native_show_window() {
    let _window_state_guard = WINDOW_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let title: Vec<u16> = "SoundMirror PC Sender\0".encode_utf16().collect();
    unsafe {
        let hwnd = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr()));
        if hwnd.0 != 0 {
            // Add to taskbar (WS_EX_APPWINDOW style shows taskbar icon)
            let mut style = GetWindowLongW(hwnd, GWL_EXSTYLE);
            style &= !(WS_EX_TOOLWINDOW.0 as i32);
            style |= WS_EX_APPWINDOW.0 as i32;
            let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, style);

            // Restore window
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn request_gui_show() {
    SHOW_WINDOW_FLAG.store(true, Ordering::Release);
    // The native window must be visible before request_repaint(): eframe 0.26's
    // Windows runner otherwise turns an expired invisible-window deadline into a
    // RedrawWindow busy-loop.
    native_show_window();
    GUI_VISIBLE.store(true, Ordering::Release);
    if let Some(ctx) = GUI_CONTEXT.get() {
        ctx.request_repaint();
    }
}

fn hide_window_with_followup() {
    native_minimize_to_tray();
    // winit can briefly restore APPWINDOW after a minimize/close transition. Do the
    // two rare follow-up corrections on a short-lived helper instead of waking the
    // invisible eframe viewport and burning a core indefinitely.
    thread::spawn(|| {
        for delay_ms in [50, 150] {
            thread::sleep(Duration::from_millis(delay_ms));
            if GUI_VISIBLE.load(Ordering::Acquire) {
                break;
            }
            native_minimize_to_tray();
        }
    });
}

fn native_window_is_minimized() -> bool {
    let title: Vec<u16> = "SoundMirror PC Sender\0".encode_utf16().collect();
    unsafe {
        let hwnd = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr()));
        hwnd.0 != 0 && IsIconic(hwnd).as_bool()
    }
}

// GUI Application Structure using eframe/egui
struct SoundMirrorApp {
    autostart: bool,
    output_volume_percent: u32,
    show_window: bool,
    startup_hidden: bool,
}

fn setup_custom_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    
    // Install Korean font (Malgun Gothic) from Windows system fonts directory to fix tofu 'ㅁㅁㅁㅁ' boxes
    if let Ok(font_data) = std::fs::read(r"C:\Windows\Fonts\malgun.ttf") {
        fonts.font_data.insert(
            "malgun".to_owned(),
            egui::FontData::from_owned(font_data),
        );
        
        fonts.families.get_mut(&egui::FontFamily::Proportional).unwrap()
            .insert(0, "malgun".to_owned());
            
        fonts.families.get_mut(&egui::FontFamily::Monospace).unwrap()
            .push("malgun".to_owned());
    }
    
    ctx.set_fonts(fonts);
}

impl SoundMirrorApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let _ = GUI_CONTEXT.set(cc.egui_ctx.clone());
        setup_custom_fonts(&cc.egui_ctx);

        // Apply Premium Light Mode Styles to egui Context (Matching Android App)
        let mut visuals = egui::Visuals::light();
        visuals.widgets.noninteractive.bg_fill = egui::Color32::from_rgb(244, 247, 251); // Light blue-gray background
        visuals.widgets.inactive.bg_fill = egui::Color32::WHITE;                         // White cards
        visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(234, 243, 255);        // Light blue hover
        visuals.widgets.active.bg_fill = egui::Color32::from_rgb(0, 122, 255);           // Accent blue
        // Checkbox border visibility
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.5, egui::Color32::from_rgb(190, 198, 210));
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.5, egui::Color32::from_rgb(0, 122, 255));
        cc.egui_ctx.set_visuals(visuals);

        Self {
            autostart: is_autostart_enabled(),
            output_volume_percent: get_output_volume_percent(),
            show_window: false,
            startup_hidden: false,
        }
    }
}

impl eframe::App for SoundMirrorApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // NativeOptions starts invisible. Never schedule a repaint while invisible:
        // eframe 0.26 cannot receive RedrawRequested for that window and otherwise
        // spins NtUserRedrawWindow at one full CPU core.
        if !self.startup_hidden {
            self.startup_hidden = true;
            self.show_window = false;
            GUI_VISIBLE.store(false, Ordering::Release);
            hide_window_with_followup();
            return;
        }

        // Intercept viewport close request — hide to tray via native Win32 API
        if ctx.input(|i: &egui::InputState| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.show_window = false;
            GUI_VISIBLE.store(false, Ordering::Release);
            hide_window_with_followup();
        }

        // Treat the title-bar minimize button as "send to tray" as well.
        if self.show_window &&
            (ctx.input(|i| i.viewport().minimized == Some(true)) || native_window_is_minimized())
        {
            self.show_window = false;
            GUI_VISIBLE.store(false, Ordering::Release);
            hide_window_with_followup();
        }

        // Check if background thread requested window show (tray click / menu "open")
        if SHOW_WINDOW_FLAG.compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            self.show_window = true;
            GUI_VISIBLE.store(true, Ordering::Release);
        }

        // Hidden mode is fully event-driven. Tray/menu handlers make the native
        // window visible first and then wake this context exactly once.
        if !self.show_window {
            return;
        }

        egui::CentralPanel::default().show(ctx, |ui: &mut egui::Ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui: &mut egui::Ui| {
            ui.vertical_centered(|ui: &mut egui::Ui| {
                ui.add_space(8.0);
                ui.heading(egui::RichText::new("SoundMirror").strong().color(egui::Color32::from_rgb(17, 24, 39)).size(24.0));
                ui.label(egui::RichText::new("PC 사운드 무선 미러링 송신기").color(egui::Color32::from_rgb(107, 114, 128)).size(12.0));
                ui.add_space(10.0);
            });

            let clients = clients_snapshot();
            let connected = !clients.is_empty();

            // 1. Compact connection status (the decorative visualizer stays removed).
            egui::Frame::none()
                .fill(egui::Color32::WHITE)
                .rounding(8.0)
                .inner_margin(12.0)
                .show(ui, |ui: &mut egui::Ui| {
                    let text = if connected { "● 연결됨" } else { "○ 대기 중" };
                    let color = if connected {
                        egui::Color32::from_rgb(24, 160, 88)
                    } else {
                        egui::Color32::from_rgb(107, 114, 128)
                    };
                    ui.label(egui::RichText::new(text).color(color).strong());
                });
            ui.add_space(10.0);

            // 2. Loopback Capture Info Card
            egui::Frame::none()
                .fill(egui::Color32::WHITE)
                .rounding(8.0)
                .inner_margin(12.0)
                .show(ui, |ui: &mut egui::Ui| {
                    ui.vertical(|ui: &mut egui::Ui| {
                        ui.label(egui::RichText::new("루프백 캡처 상태").strong().color(egui::Color32::from_rgb(55, 65, 81)));
                        ui.add_space(6.0);
                        
                        let device_name = get_active_device_name();
                        let sample_rate = get_active_sample_rate();
                        
                        ui.horizontal(|ui: &mut egui::Ui| {
                            ui.label(egui::RichText::new("오디오 장치:").color(egui::Color32::from_rgb(122, 132, 148)));
                            ui.label(egui::RichText::new(&device_name).strong().color(egui::Color32::from_rgb(17, 24, 39)));
                        });
                        ui.horizontal(|ui: &mut egui::Ui| {
                            ui.label(egui::RichText::new("샘플 레이트:").color(egui::Color32::from_rgb(122, 132, 148)));
                            ui.label(egui::RichText::new(format!("{} Hz", sample_rate)).strong().color(egui::Color32::from_rgb(17, 24, 39)));
                        });
                        ui.horizontal(|ui: &mut egui::Ui| {
                            ui.label(egui::RichText::new("네트워크 IP:").color(egui::Color32::from_rgb(122, 132, 148)));
                            ui.label(egui::RichText::new(get_local_ip()).strong().color(egui::Color32::from_rgb(0, 122, 255)));
                        });
                    });
                });
            ui.add_space(10.0);

            // 3. Connected Mobile Clients Card
            egui::Frame::none()
                .fill(egui::Color32::WHITE)
                .rounding(8.0)
                .inner_margin(12.0)
                .show(ui, |ui: &mut egui::Ui| {
                    ui.vertical(|ui: &mut egui::Ui| {
                        ui.label(egui::RichText::new(format!("연결된 스마트폰 ({})", clients.len())).strong().color(egui::Color32::from_rgb(55, 65, 81)));
                        ui.add_space(6.0);
                        if clients.is_empty() {
                            ui.label(egui::RichText::new("대기 중... 스마트폰 앱에서 연결해 주세요.").color(egui::Color32::from_rgb(122, 132, 148)).italics());
                        } else {
                            for client in &clients {
                                let codec_name = match client.codec {
                                    5 => format!("OPUS ({}kbps)", client.opus_bitrate_bps / 1000),
                                    6 => "FLAC (자동 무손실)".to_string(),
                                    _ => "PCM16 (1536kbps)".to_string(),
                                };
                                ui.horizontal(|ui: &mut egui::Ui| {
                                    ui.label(egui::RichText::new("📱").size(14.0));
                                    ui.label(egui::RichText::new(client.addr.ip().to_string()).strong().color(egui::Color32::from_rgb(17, 24, 39)));
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui: &mut egui::Ui| {
                                        ui.label(egui::RichText::new(codec_name).color(egui::Color32::from_rgb(0, 122, 255)).strong());
                                    });
                                });
                            }
                        }
                    });
                });
            ui.add_space(10.0);

            // 4. Output and startup settings card
            egui::Frame::none()
                .fill(egui::Color32::WHITE)
                .rounding(8.0)
                .inner_margin(12.0)
                .show(ui, |ui: &mut egui::Ui| {
                    ui.vertical(|ui: &mut egui::Ui| {
                        ui.label(egui::RichText::new("송신 볼륨").strong().color(egui::Color32::from_rgb(55, 65, 81)));
                        ui.horizontal(|ui: &mut egui::Ui| {
                            let response = ui.add(
                                egui::Slider::new(&mut self.output_volume_percent, 0..=200)
                                    .suffix("%")
                                    .show_value(true),
                            );
                            if response.changed() {
                                set_output_volume_percent(self.output_volume_percent);
                                save_output_volume_percent(self.output_volume_percent);
                            }
                        });
                        ui.label(egui::RichText::new("휴대폰으로 보내는 소리에만 적용됩니다. 100% 초과는 큰 소리에서 왜곡될 수 있습니다.").color(egui::Color32::from_rgb(122, 132, 148)).size(10.5));
                        ui.add_space(8.0);
                        let prev = self.autostart;
                        ui.checkbox(&mut self.autostart, "윈도우 시작 시 자동 실행");
                        if self.autostart != prev {
                            let _ = set_autostart(self.autostart);
                        }
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new("💡 창을 닫으면 완전히 꺼지지 않고 트레이로 숨겨집니다.").color(egui::Color32::from_rgb(122, 132, 148)).size(10.5));
                    });
                });
            ui.add_space(4.0);
                });
        });

        // No animated visualizer remains, so a modest status refresh avoids wasting
        // CPU while keeping device/client changes responsive in the visible window.
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

// Load tray icon from embedded PNG bytes
fn create_tray_icon_image() -> tray_icon::Icon {
    let bytes = include_bytes!("../icon.png");
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .expect("Failed to load embedded icon.png")
        .to_rgba8();
    let (width, height) = img.dimensions();
    tray_icon::Icon::from_rgba(img.into_raw(), width, height).unwrap()
}

fn load_egui_icon() -> egui::IconData {
    let bytes = include_bytes!("../icon.png");
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .expect("Failed to load embedded icon.png")
        .to_rgba8();
    let (width, height) = img.dimensions();
    egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }
}

fn main() {
    // Single-instance guard: a named mutex shared across processes. If one already
    // exists, another sender is running — bring its window to the front and exit so
    // we never get two senders fighting over the control port on one PC.
    let mutex_name: Vec<u16> = "Global\\SoundMirrorSender_SingleInstance\0".encode_utf16().collect();
    let _instance_mutex = unsafe { CreateMutexW(None, true, PCWSTR(mutex_name.as_ptr())) };
    let already_running = unsafe { GetLastError() }
        .err()
        .and_then(|e| WIN32_ERROR::from_error(&e))
        .map(|code| code == ERROR_ALREADY_EXISTS)
        .unwrap_or(false);
    if already_running {
        // Ask the primary process to update its own UI state as well as the native
        // window. A direct ShowWindow here would leave its show_window flag false.
        if let Ok(socket) = UdpSocket::bind("127.0.0.1:0") {
            let _ = socket.send_to(b"SM_SHOW_GUI", ("127.0.0.1", CONTROL_PORT));
        }
        std::process::exit(0);
    }

    // Ensure the firewall lets the phone reach our control port (UAC once).
    ensure_firewall_rule();

    // Cache the primary IP up front so the GUI and beacon have it immediately.
    set_local_ip(primary_ipv4());
    set_output_volume_percent(load_output_volume_percent());

    // Long-lived discovery + control + device-watch threads. These persist for the
    // whole app lifetime so the capture loop below can restart freely.
    thread::spawn(beacon_loop);
    thread::spawn(control_loop);
    thread::spawn(device_monitor_loop);

    // Core audio capture loop. Restarts itself when the default output device changes.
    thread::spawn(|| {
        let mut client_seqs: HashMap<SocketAddrV4, u32> = HashMap::new();
        while RUNNING.load(Ordering::Relaxed) {
            if let Err(e) = run_audio(&mut client_seqs) {
                eprintln!("Error running audio loop: {:?}", e);
                thread::sleep(Duration::from_millis(500));
            }
        }
    });

    let icon_data = load_egui_icon();

    // Build System Tray Menu on the main thread so that it is associated with the main thread's message queue.
    let tray_menu = Menu::new();
    let open_item = MenuItem::with_id("open", "열기", true, None);
    let exit_item = MenuItem::with_id("exit", "종료", true, None);
    let _ = tray_menu.append_items(&[&open_item, &exit_item]);

    let _tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(tray_menu))
        .with_tooltip("SoundMirror Sender")
        .with_icon(create_tray_icon_image())
        .build()
        .ok();

    // Spawn handlers for the events generated by this tray icon
    thread::spawn(|| {
        while let Ok(event) = TrayIconEvent::receiver().recv() {
            if let TrayIconEvent::Click { button: tray_icon::MouseButton::Left, .. } = event {
                request_gui_show();
            }
        }
    });

    thread::spawn(|| {
        while let Ok(event) = MenuEvent::receiver().recv() {
            if event.id == "open" {
                request_gui_show();
            } else if event.id == "exit" {
                RUNNING.store(false, Ordering::Relaxed);
                std::process::exit(0);
            }
        }
    });

    // eframe stops repainting as soon as Windows marks the viewport minimized, so its
    // next update is not guaranteed to run the minimize-to-tray branch above. Watch
    // only while the GUI is visible and hide the iconic native window promptly. In
    // tray mode this backs off to four cheap atomic checks per second.
    thread::spawn(|| {
        while RUNNING.load(Ordering::Relaxed) {
            if GUI_VISIBLE.load(Ordering::Acquire) {
                native_hide_if_minimized();
                thread::sleep(Duration::from_millis(25));
            } else {
                thread::sleep(Duration::from_millis(250));
            }
        }
    });

    // Run the native eframe GUI
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SoundMirror PC Sender")
            .with_inner_size([380.0, 560.0])
            .with_resizable(false)
            .with_maximize_button(false)
            .with_visible(false)
            .with_icon(icon_data),
        ..Default::default()
    };

    let _ = eframe::run_native(
        "SoundMirror PC Sender",
        options,
        Box::new(|cc| Box::new(SoundMirrorApp::new(cc))),
    );
}
