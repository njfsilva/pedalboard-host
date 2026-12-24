//! The sound formats beyond WAV and AIFF. The original registers WAV, AIFF, FLAC, Ogg Vorbis and
//! Windows Media in that order (registerBasicFormats 0x1400ab750); the last hands MP3, WMA and the
//! like to Windows' own decoders (Wmvcore.dll, extensions at 0x1403f9e58). Here FLAC and Ogg Vorbis
//! are decoded in-process, and everything else goes to Windows' current media decoders (Media
//! Foundation), loaded only when a file needs them.

use std::ffi::c_void;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::OnceLock;
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

/// Every channel's samples, and the sample rate.
pub(super) type Samples = (Vec<Vec<f32>>, f64);

/// The kinds of sound file the board takes when dropped and the file boxes offer: the original's
/// drop list (0x140283690, 0x140417378 to 0x140417398) and MP3, which its Windows Media format
/// reads too (0x14041a564).
pub const SOUND_TYPES: [&str; 7] = ["wav", "aif", "aiff", "ogg", "flac", "wma", "mp3"];

/// Which reader a file needs, as its first bytes tell (JUCE picks by the name's ending; a file
/// named for the wrong kind still plays here).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Format {
    Wav,
    Aiff,
    /// FLAC, starting this many bytes in (after an ID3 tag some taggers put in front).
    Flac(u64),
    Ogg,
    /// Anything else, for Windows to try.
    Other,
}

pub(super) fn sniff(path: &Path) -> Result<Format, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut head = read_head(&mut f)?;
    let at = id3_len(&head);
    if at != 0 {
        f.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
        head = read_head(&mut f)?;
    }
    Ok(match &head[..4] {
        b"RIFF" | b"RF64" | b"BW64" if &head[8..] == b"WAVE" => Format::Wav,
        b"FORM" => Format::Aiff,
        b"fLaC" => Format::Flac(at),
        b"OggS" => Format::Ogg,
        _ => Format::Other,
    })
}

/// The first 12 bytes, zero-filled past the end of a shorter file.
fn read_head(f: &mut File) -> Result<[u8; 12], String> {
    let mut buf = Vec::with_capacity(12);
    f.by_ref().take(12).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let mut head = [0u8; 12];
    head[..buf.len()].copy_from_slice(&buf);
    Ok(head)
}

/// The length of an ID3v2 tag at the start (header, body and footer), or 0 when there is none.
fn id3_len(head: &[u8]) -> u64 {
    if head.len() < 10 || &head[..3] != b"ID3" {
        return 0;
    }
    let body = head[6..10].iter().fold(0u64, |n, &b| (n << 7) + (b & 0x7f) as u64);
    10 + body + if head[5] & 0x10 != 0 { 10 } else { 0 }
}

pub(super) fn read_flac(path: &Path, at: u64) -> Result<Samples, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
    let mut r = claxon::FlacReader::new(f).map_err(|e| e.to_string())?;
    let info = r.streaminfo();
    let ch = info.channels.max(1) as usize;
    let scale = 1.0 / (1u64 << (info.bits_per_sample.clamp(1, 32) - 1)) as f32;
    let mut data = vec![Vec::new(); ch];
    let mut blocks = r.blocks();
    let mut buf = Vec::new();
    while let Some(block) = blocks.read_next_or_eof(buf).map_err(|e| e.to_string())? {
        for (c, d) in data.iter_mut().enumerate().take(block.channels() as usize) {
            d.extend(block.channel(c as u32).iter().map(|&s| s as f32 * scale));
        }
        buf = block.into_buffer();
    }
    Ok((data, info.sample_rate as f64))
}

pub(super) fn read_ogg(path: &Path) -> Result<Samples, String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let mut r = lewton::inside_ogg::OggStreamReader::new(BufReader::new(f)).map_err(|e| e.to_string())?;
    let ch = (r.ident_hdr.audio_channels as usize).max(1);
    let rate = r.ident_hdr.audio_sample_rate as f64;
    let mut data = vec![Vec::new(); ch];
    while let Some(packet) = r.read_dec_packet_generic::<Vec<Vec<f32>>>().map_err(|e| e.to_string())? {
        for (d, p) in data.iter_mut().zip(packet) {
            d.extend(p);
        }
    }
    Ok((data, rate))
}

// ---- Windows' media decoders (Media Foundation) ----

const NO_DECODERS: &str = "Windows' media decoders aren't installed (the Media Feature Pack adds them)";
const MF_VERSION: u32 = 0x0002_0070;
const MFSTARTUP_LITE: u32 = 1;
const ALL_STREAMS: u32 = 0xFFFF_FFFE;
const FIRST_AUDIO: u32 = 0xFFFF_FFFD;
const READER_ERROR: u32 = 0x1;
const END_OF_STREAM: u32 = 0x2;
const TYPE_CHANGED: u32 = 0x20;
/// Reads in a row that bring neither sound nor the end before giving up.
const MAX_EMPTY_READS: u32 = 100_000;

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Guid(u32, u16, u16, [u8; 8]);

const fn guid(v: u128) -> Guid {
    Guid((v >> 96) as u32, (v >> 80) as u16, (v >> 64) as u16, (v as u64).to_be_bytes())
}

const MT_MAJOR_TYPE: Guid = guid(0x48eba18e_f8c9_4687_bf11_0a74c9f96a8f);
const MT_SUBTYPE: Guid = guid(0xf7e34c9a_42e8_4714_b74b_cb29d72c35e5);
const AUDIO: Guid = guid(0x73647561_0000_0010_8000_00aa00389b71);
const FLOAT: Guid = guid(0x00000003_0000_0010_8000_00aa00389b71);
const PCM: Guid = guid(0x00000001_0000_0010_8000_00aa00389b71);
const NUM_CHANNELS: Guid = guid(0x37e48bf5_645e_4c5b_89de_ada9e29b696a);
const SAMPLES_PER_SECOND: Guid = guid(0x5faeeae7_0290_4c31_9e8a_c534f68d9dba);
const BITS_PER_SAMPLE: Guid = guid(0xf2deb57f_40fa_4764_aa33_ed4f2d1ff669);

type StartupFn = unsafe extern "system" fn(u32, u32) -> i32;
type ShutdownFn = unsafe extern "system" fn() -> i32;
type CreateMediaTypeFn = unsafe extern "system" fn(*mut *mut c_void) -> i32;
type CreateReaderFn = unsafe extern "system" fn(*const u16, *mut c_void, *mut *mut c_void) -> i32;

// Interface methods by their place in the method table.
type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
const RELEASE: usize = 2;
type SetStreamSelectionFn = unsafe extern "system" fn(*mut c_void, u32, i32) -> i32;
const SET_STREAM_SELECTION: usize = 4;
type GetCurrentMediaTypeFn = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32;
const GET_CURRENT_MEDIA_TYPE: usize = 6;
type SetCurrentMediaTypeFn = unsafe extern "system" fn(*mut c_void, u32, *mut u32, *mut c_void) -> i32;
const SET_CURRENT_MEDIA_TYPE: usize = 7;
type ReadSampleFn = unsafe extern "system" fn(*mut c_void, u32, u32, *mut u32, *mut u32, *mut i64, *mut *mut c_void) -> i32;
const READ_SAMPLE: usize = 9;
type GetUint32Fn = unsafe extern "system" fn(*mut c_void, *const Guid, *mut u32) -> i32;
const GET_UINT32: usize = 7;
type GetGuidFn = unsafe extern "system" fn(*mut c_void, *const Guid, *mut Guid) -> i32;
const GET_GUID: usize = 10;
type SetGuidFn = unsafe extern "system" fn(*mut c_void, *const Guid, *const Guid) -> i32;
const SET_GUID: usize = 24;
type ToContiguousBufferFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
const CONVERT_TO_CONTIGUOUS_BUFFER: usize = 41;
type LockFn = unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> i32;
const LOCK: usize = 3;
type UnlockFn = unsafe extern "system" fn(*mut c_void) -> i32;
const UNLOCK: usize = 4;

/// Media Foundation's entry points, loaded once, when a file first needs them, so the program
/// still starts on Windows editions without media decoders.
struct MediaFoundation {
    startup: StartupFn,
    shutdown: ShutdownFn,
    create_media_type: CreateMediaTypeFn,
    create_reader: CreateReaderFn,
    _libraries: [libloading::Library; 2],
}

fn media_foundation() -> Option<&'static MediaFoundation> {
    static MF: OnceLock<Option<MediaFoundation>> = OnceLock::new();
    MF.get_or_init(|| unsafe {
        use libloading::os::windows::{Library, LOAD_LIBRARY_SEARCH_SYSTEM32};
        let plat = Library::load_with_flags("mfplat.dll", LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let readwrite = Library::load_with_flags("mfreadwrite.dll", LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let startup: StartupFn = *plat.get(b"MFStartup\0").ok()?;
        let shutdown: ShutdownFn = *plat.get(b"MFShutdown\0").ok()?;
        let create_media_type: CreateMediaTypeFn = *plat.get(b"MFCreateMediaType\0").ok()?;
        let create_reader: CreateReaderFn = *readwrite.get(b"MFCreateSourceReaderFromURL\0").ok()?;
        Some(MediaFoundation { startup, shutdown, create_media_type, create_reader, _libraries: [plat.into(), readwrite.into()] })
    })
    .as_ref()
}

/// A COM object, released when dropped.
struct Com(*mut c_void);

impl Com {
    fn null() -> Com {
        Com(null_mut())
    }

    fn out(&mut self) -> *mut *mut c_void {
        &mut self.0
    }

    /// The object's method in `slot` of its method table, as the function type it has.
    unsafe fn method<F>(&self, slot: usize) -> F {
        let table = *(self.0 as *const *const *const c_void);
        std::mem::transmute_copy::<*const c_void, F>(&*table.add(slot))
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { self.method::<ReleaseFn>(RELEASE)(self.0) };
        }
    }
}

/// The plain wording for a Windows error code.
fn why(code: i32) -> String {
    match code as u32 {
        0xC00D_36C4 => "Windows can't read this kind of sound file".into(),
        0xC00D_36B3 => "the file holds no sound".into(),
        0xC00D_5212 | 0xC00D_36B4 => "Windows has no decoder for the sound in this file".into(),
        0x8007_0002 | 0x8007_0003 => "the file wasn't found".into(),
        c => format!("Windows couldn't read the sound in this file (error 0x{c:08X})"),
    }
}

fn check(code: i32) -> Result<(), String> {
    if code < 0 { Err(why(code)) } else { Ok(()) }
}

/// Decodes a whole file with Windows' media decoders: the first sound track, as 32-bit float
/// samples where the decoder gives them, otherwise as whole numbers.
pub(super) fn read_media(path: &Path) -> Result<Samples, String> {
    let mf = media_foundation().ok_or(NO_DECODERS)?;
    let url: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // On a thread of its own, which can join COM's shared apartment whatever the window's
    // thread has set up.
    std::thread::Builder::new()
        .name("sound file decoder".into())
        .spawn(move || unsafe { decode(mf, &url) })
        .map_err(|e| e.to_string())?
        .join()
        .unwrap_or_else(|_| Err("Windows' decoder stopped unexpectedly".into()))
}

unsafe fn decode(mf: &MediaFoundation, url: &[u16]) -> Result<Samples, String> {
    let com = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as _);
    let started = (mf.startup)(MF_VERSION, MFSTARTUP_LITE);
    // Every object is released inside read_stream, before Media Foundation shuts down.
    let out = if started < 0 { Err(why(started)) } else { read_stream(mf, url) };
    if started >= 0 {
        (mf.shutdown)();
    }
    if com >= 0 {
        CoUninitialize();
    }
    out
}

unsafe fn read_stream(mf: &MediaFoundation, url: &[u16]) -> Result<Samples, String> {
    let mut reader = Com::null();
    check((mf.create_reader)(url.as_ptr(), null_mut(), reader.out()))?;
    let select: SetStreamSelectionFn = reader.method(SET_STREAM_SELECTION);
    check(select(reader.0, ALL_STREAMS, 0))?;
    check(select(reader.0, FIRST_AUDIO, 1))?;
    let set_type: SetCurrentMediaTypeFn = reader.method(SET_CURRENT_MEDIA_TYPE);
    let mut res = 0;
    for sub in [FLOAT, PCM] {
        let mut t = Com::null();
        check((mf.create_media_type)(t.out()))?;
        let set_guid: SetGuidFn = t.method(SET_GUID);
        check(set_guid(t.0, &MT_MAJOR_TYPE, &AUDIO))?;
        check(set_guid(t.0, &MT_SUBTYPE, &sub))?;
        res = set_type(reader.0, FIRST_AUDIO, null_mut(), t.0);
        if res >= 0 {
            break;
        }
    }
    check(res)?;
    let mut layout = Layout::of(&reader)?;
    let mut data = vec![Vec::new(); layout.channels];
    let read: ReadSampleFn = reader.method(READ_SAMPLE);
    let mut empty = 0;
    loop {
        let (mut stream, mut flags, mut time) = (0u32, 0u32, 0i64);
        let mut sample = Com::null();
        check(read(reader.0, FIRST_AUDIO, 0, &mut stream, &mut flags, &mut time, sample.out()))?;
        if flags & READER_ERROR != 0 {
            return Err("Windows' decoder failed partway through the file".into());
        }
        if flags & TYPE_CHANGED != 0 {
            layout = Layout::of(&reader)?;
            if data.len() < layout.channels {
                data.resize(layout.channels, Vec::new());
            }
        }
        if sample.0.is_null() {
            empty += 1;
            if empty > MAX_EMPTY_READS {
                return Err("Windows' decoder stopped giving sound".into());
            }
        } else {
            empty = 0;
            let mut buf = Com::null();
            check(sample.method::<ToContiguousBufferFn>(CONVERT_TO_CONTIGUOUS_BUFFER)(sample.0, buf.out()))?;
            let (mut p, mut max, mut len) = (null_mut(), 0u32, 0u32);
            check(buf.method::<LockFn>(LOCK)(buf.0, &mut p, &mut max, &mut len))?;
            let res = if p.is_null() || len == 0 { Ok(()) } else { layout.take(std::slice::from_raw_parts(p, len as usize), &mut data) };
            buf.method::<UnlockFn>(UNLOCK)(buf.0);
            res?;
        }
        if flags & END_OF_STREAM != 0 {
            break;
        }
    }
    Ok((data, layout.rate))
}

/// How the decoded samples are laid out.
struct Layout {
    channels: usize,
    rate: f64,
    bits: u32,
    float: bool,
}

impl Layout {
    unsafe fn of(reader: &Com) -> Result<Layout, String> {
        let mut t = Com::null();
        check(reader.method::<GetCurrentMediaTypeFn>(GET_CURRENT_MEDIA_TYPE)(reader.0, FIRST_AUDIO, t.out()))?;
        let number = |key: &Guid| {
            let mut v = 0u32;
            if t.method::<GetUint32Fn>(GET_UINT32)(t.0, key, &mut v) < 0 { 0 } else { v }
        };
        let mut sub = Guid::default();
        t.method::<GetGuidFn>(GET_GUID)(t.0, &MT_SUBTYPE, &mut sub);
        let l = Layout { channels: number(&NUM_CHANNELS) as usize, rate: number(&SAMPLES_PER_SECOND) as f64, bits: number(&BITS_PER_SAMPLE), float: sub == FLOAT };
        if l.channels == 0 || l.rate <= 0.0 {
            return Err("Windows' decoder gave no sound format".into());
        }
        Ok(l)
    }

    /// Adds interleaved little-endian samples to each channel.
    fn take(&self, b: &[u8], data: &mut [Vec<f32>]) -> Result<(), String> {
        let read: fn(&[u8]) -> f32 = match (self.float, self.bits) {
            (true, 32) => |s| f32::from_le_bytes([s[0], s[1], s[2], s[3]]),
            (true, 64) => |s| f64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]) as f32,
            (false, 8) => |s| (s[0] as f32 - 128.0) / 128.0,
            (false, 16) => |s| i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0,
            (false, 24) => |s| i32::from_le_bytes([0, s[0], s[1], s[2]]) as f32 / 2147483648.0,
            (false, 32) => |s| i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2147483648.0,
            _ => return Err(format!("Windows' decoder gave {}-bit samples, which can't be played here", self.bits)),
        };
        let bytes = self.bits as usize / 8;
        for frame in b.chunks_exact(bytes * self.channels) {
            for (d, s) in data.iter_mut().zip(frame.chunks_exact(bytes)) {
                d.push(read(s));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_file(name: &str, bytes: &[u8]) -> PathBuf {
        let p = std::env::temp_dir().join(format!("pedalhost-test-{}-{name}", std::process::id()));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    fn crc8(b: &[u8]) -> u8 {
        b.iter().fold(0u8, |mut c, &x| {
            c ^= x;
            for _ in 0..8 {
                c = if c & 0x80 != 0 { (c << 1) ^ 0x07 } else { c << 1 };
            }
            c
        })
    }

    fn crc16(b: &[u8]) -> u16 {
        b.iter().fold(0u16, |mut c, &x| {
            c ^= (x as u16) << 8;
            for _ in 0..8 {
                c = if c & 0x8000 != 0 { (c << 1) ^ 0x8005 } else { c << 1 };
            }
            c
        })
    }

    /// A FLAC stream of one 16-frame block, 16-bit stereo at 44100 Hz, stored uncompressed.
    fn flac(l: &[i16; 16], r: &[i16; 16]) -> Vec<u8> {
        let mut b = b"fLaC".to_vec();
        b.extend([0x80, 0, 0, 34]);
        b.extend([0, 16, 0, 16, 0, 0, 0, 0, 0, 0]);
        b.extend(((44100u64 << 44) | (1 << 41) | (15 << 36) | 16).to_be_bytes());
        b.extend([0u8; 16]);
        // Sync, block size from the header's end, 44.1 kHz, independent stereo, 16 bits, frame 0.
        let mut frame = vec![0xFF, 0xF8, 0x69, 0x18, 0x00, 15];
        frame.push(crc8(&frame));
        for ch in [l, r] {
            frame.push(0x02);
            for s in ch {
                frame.extend(s.to_be_bytes());
            }
        }
        let crc = crc16(&frame);
        frame.extend(crc.to_be_bytes());
        b.extend(frame);
        b
    }

    #[test]
    fn flac_files_decode_and_a_tag_in_front_is_skipped() {
        let l: [i16; 16] = std::array::from_fn(|i| i as i16 * 1000);
        let r: [i16; 16] = std::array::from_fn(|i| i as i16 * -2000);
        let stream = flac(&l, &r);
        let tagged = [&b"ID3\x03\x00\x00\x00\x00\x00\x05"[..], &[0u8; 5], &stream].concat();
        for (name, bytes, at) in [("plain.flac", &stream, 0), ("tagged.flac", &tagged, 15)] {
            let p = temp_file(name, bytes);
            let (format, read) = (sniff(&p), read_flac(&p, at));
            let _ = std::fs::remove_file(&p);
            assert_eq!(format, Ok(Format::Flac(at)));
            let (d, rate) = read.unwrap();
            assert_eq!(rate, 44100.0);
            assert_eq!(d, vec![l.map(|s| s as f32 / 32768.0).to_vec(), r.map(|s| s as f32 / 32768.0).to_vec()]);
        }
    }

    #[test]
    fn the_first_bytes_pick_the_reader() {
        let cases: [(&[u8], Format); 5] = [
            (b"RIFF\0\0\0\0WAVEfmt ", Format::Wav),
            (b"RIFF\0\0\0\0AVI LIST", Format::Other),
            (b"FORM\0\0\0\0AIFF", Format::Aiff),
            (b"OggS\0\x02", Format::Ogg),
            (b"\xFF\xFB\x90\x00", Format::Other),
        ];
        for (i, (bytes, want)) in cases.into_iter().enumerate() {
            let p = temp_file(&format!("head{i}"), bytes);
            let got = sniff(&p);
            let _ = std::fs::remove_file(&p);
            assert_eq!(got, Ok(want), "case {i}");
        }
        assert_eq!(id3_len(b"ID3\x04\x00\x10\x00\x00\x01\x7f"), 10 + 255 + 10);
    }

    #[test]
    fn windows_decoders_read_a_wav_file() {
        if media_foundation().is_none() {
            eprintln!("{NO_DECODERS}; skipped");
            return;
        }
        let p = std::env::temp_dir().join(format!("pedalhost-test-{}-windows.wav", std::process::id()));
        let spec = hound::WavSpec { channels: 2, sample_rate: 22050, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&p, spec).unwrap();
        for i in 0..1000i32 {
            w.write_sample((i * 30) as i16).unwrap();
            w.write_sample((i * -30) as i16).unwrap();
        }
        w.finalize().unwrap();
        let got = read_media(&p);
        let _ = std::fs::remove_file(&p);
        let (d, rate) = got.unwrap();
        assert_eq!((d.len(), rate, d[0].len()), (2, 22050.0, 1000));
        assert!((d[0][500] - 15000.0 / 32768.0).abs() < 1e-4, "{}", d[0][500]);
        assert!((d[1][500] + 15000.0 / 32768.0).abs() < 1e-4, "{}", d[1][500]);

        let p = temp_file("not-sound.mp3", b"just some words, no sound at all");
        let got = read_media(&p);
        let _ = std::fs::remove_file(&p);
        assert!(got.is_err());
    }

    static COM_RELEASES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    #[repr(C)]
    struct FakeVtbl {
        _slot0: unsafe extern "system" fn(*mut c_void) -> u32,
        _slot1: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct FakeCom {
        vtbl: &'static FakeVtbl,
    }

    unsafe extern "system" fn release_com(_: *mut c_void) -> u32 {
        COM_RELEASES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        0
    }

    static FAKE_VTBL: FakeVtbl = FakeVtbl { _slot0: release_com, _slot1: release_com, release: release_com };

    #[test]
    fn id3_tags_are_measured_including_footer_flag_and_bad_heads() {
        assert_eq!(id3_len(b""), 0);
        assert_eq!(id3_len(b"ID3"), 0);
        assert_eq!(id3_len(b"ID3\x04\x00\x10\x00\x00\x00"), 0);
        assert_eq!(id3_len(b"not an id3 tag"), 0);
        assert_eq!(id3_len(b"ID3\x04\x00\x00\x00\x00\x00\x00"), 10);
        assert_eq!(id3_len(b"ID3\x04\x00\x01\x7f\x7f\x7f\x7f"), 10 + 0x0fff_ffff);
        // High bits in the size bytes are ignored, and low flag bits don't add a footer.
        assert_eq!(id3_len(b"ID3\x04\x00\x01\x80\x80\x80\x80"), 10);
        assert_eq!(id3_len(b"ID3\x04\x00\x10\x00\x00\x00\x01"), 10 + 1 + 10);
    }

    #[test]
    fn sniff_reads_rf64_bw64_short_files_and_rejects_missing_ones() {
        let cases: [(&[u8], Format); 5] = [
            (b"RF64\0\0\0\0WAVE", Format::Wav),
            (b"BW64\0\0\0\0WAVE", Format::Wav),
            (b"RF64\0\0\0\0AVI ", Format::Other),
            (b"RIFF", Format::Other),
            (b"FORM\0\0\0\0", Format::Aiff),
        ];
        for (i, (bytes, want)) in cases.into_iter().enumerate() {
            let p = temp_file(&format!("sniff{i}"), bytes);
            let got = sniff(&p);
            let _ = std::fs::remove_file(&p);
            assert_eq!(got, Ok(want), "case {i}");
        }
        let missing = std::env::temp_dir().join(format!("pedalhost-test-{}-missing.sound", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        assert!(sniff(&missing).is_err());
    }

    #[test]
    fn ogg_reader_reports_bad_and_missing_files_instead_of_silence() {
        let bad = temp_file("bad.ogg", b"OggS not a vorbis stream");
        assert!(read_ogg(&bad).is_err());
        let _ = std::fs::remove_file(&bad);
        let missing = std::env::temp_dir().join(format!("pedalhost-test-{}-missing.ogg", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        assert!(read_ogg(&missing).is_err());
    }

    #[test]
    fn guids_pack_into_windows_com_memory_order() {
        let g = guid(0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00);
        assert_eq!((g.0, g.1, g.2, g.3), (0x1122_3344, 0x5566, 0x7788, [0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00]));
        assert_ne!((MT_MAJOR_TYPE.0, MT_MAJOR_TYPE.1, MT_MAJOR_TYPE.2, MT_MAJOR_TYPE.3), (0, 0, 0, [0; 8]));
        assert_ne!((guid(1).0, guid(1).1, guid(1).2, guid(1).3), (0, 0, 0, [0; 8]));
    }

    #[test]
    fn windows_error_codes_become_plain_messages_and_check_only_accepts_success() {
        assert_eq!(why(0xC00D_36C4u32 as i32), "Windows can't read this kind of sound file");
        assert_eq!(why(0xC00D_36B3u32 as i32), "the file holds no sound");
        assert_eq!(why(0xC00D_5212u32 as i32), "Windows has no decoder for the sound in this file");
        assert_eq!(why(0xC00D_36B4u32 as i32), "Windows has no decoder for the sound in this file");
        assert_eq!(why(0x8007_0002u32 as i32), "the file wasn't found");
        assert_eq!(why(0x8007_0003u32 as i32), "the file wasn't found");
        assert_eq!(why(0x8007_AB12u32 as i32), "Windows couldn't read the sound in this file (error 0x8007AB12)");
        assert_eq!(check(0), Ok(()));
        assert_eq!(check(7), Ok(()));
        assert_eq!(check(0xC00D_36B3u32 as i32), Err("the file holds no sound".into()));
    }

    #[test]
    fn com_releases_non_null_objects_through_out_and_leaves_null_alone() {
        COM_RELEASES.store(0, std::sync::atomic::Ordering::Relaxed);
        let obj = FakeCom { vtbl: &FAKE_VTBL };
        let raw = &obj as *const FakeCom as *mut c_void;
        let mut c = Com::null();
        let out = c.out();
        assert!(!out.is_null());
        unsafe { *out = raw };
        assert_eq!(c.0, raw);
        drop(c);
        assert_eq!(COM_RELEASES.load(std::sync::atomic::Ordering::Relaxed), 1);
        drop(Com::null());
        assert_eq!(COM_RELEASES.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn read_media_reports_missing_and_nonsense_files() {
        let missing = std::env::temp_dir().join(format!("pedalhost-test-{}-missing.mp3", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        assert!(read_media(&missing).is_err());
        let junk = temp_file("nonsense.mp3", b"not audio at all");
        let got = read_media(&junk);
        let _ = std::fs::remove_file(&junk);
        assert!(got.is_err());
    }

    fn layout(bits: u32, float: bool, channels: usize) -> Layout {
        Layout { channels, rate: 48000.0, bits, float }
    }

    #[test]
    fn decoder_layout_converts_every_sample_format_into_channels() {
        let mut d = vec![vec![], vec![]];
        let mut b = Vec::new();
        for (l, r) in [(1.0f32, -0.5f32), (0.25, 2.0)] {
            b.extend(l.to_le_bytes());
            b.extend(r.to_le_bytes());
        }
        layout(32, true, 2).take(&b, &mut d).unwrap();
        assert_eq!(d, vec![vec![1.0, 0.25], vec![-0.5, 2.0]]);

        let mut d = vec![vec![], vec![]];
        let mut b = Vec::new();
        for (l, r) in [(0.5f64, -1.25f64), (0.0, 1.0)] {
            b.extend(l.to_le_bytes());
            b.extend(r.to_le_bytes());
        }
        layout(64, true, 2).take(&b, &mut d).unwrap();
        assert_eq!(d, vec![vec![0.5, 0.0], vec![-1.25, 1.0]]);

        let mut d = vec![vec![], vec![]];
        layout(8, false, 2).take(&[128, 0, 255, 192], &mut d).unwrap();
        assert_eq!(d, vec![vec![0.0, 127.0 / 128.0], vec![-1.0, 0.5]]);

        let mut d = vec![vec![], vec![]];
        let mut b = Vec::new();
        for (l, r) in [(16384i16, i16::MIN), (0, -16384)] {
            b.extend(l.to_le_bytes());
            b.extend(r.to_le_bytes());
        }
        layout(16, false, 2).take(&b, &mut d).unwrap();
        assert_eq!(d, vec![vec![0.5, 0.0], vec![-1.0, -0.5]]);

        let i24 = |v: i32| {
            let b = v.to_le_bytes();
            [b[0], b[1], b[2]]
        };
        let mut d = vec![vec![], vec![]];
        let mut b = Vec::new();
        for (l, r) in [(0x40_0000i32, -0x80_0000i32), (0, -0x40_0000)] {
            b.extend(i24(l));
            b.extend(i24(r));
        }
        layout(24, false, 2).take(&b, &mut d).unwrap();
        assert_eq!(d, vec![vec![0.5, 0.0], vec![-1.0, -0.5]]);

        let mut d = vec![vec![], vec![]];
        let mut b = Vec::new();
        for (l, r) in [(0x4000_0000i32, i32::MIN), (0, -0x4000_0000)] {
            b.extend(l.to_le_bytes());
            b.extend(r.to_le_bytes());
        }
        layout(32, false, 2).take(&b, &mut d).unwrap();
        assert_eq!(d, vec![vec![0.5, 0.0], vec![-1.0, -0.5]]);
    }

    #[test]
    fn decoder_layout_rejects_unsupported_bit_depths() {
        let mut d = vec![vec![], vec![]];
        let err = layout(12, false, 2).take(&[0u8; 6], &mut d).unwrap_err();
        assert!(err.contains("12-bit"), "{err}");
        assert!(d.iter().all(|ch| ch.is_empty()));
    }
}
