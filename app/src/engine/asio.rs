//! Direct ASIO host: drivers come from HKLM\SOFTWARE\ASIO and are created as COM objects.
//! The driver's bufferSwitch callback converts samples in place and runs the patch straight away,
//! with no extra buffering, so the latency is exactly the driver's buffer size.

use super::{bridge, AudioRuntime, DeviceInfo};
use super::rt;
use crate::settings::AudioConfig;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[repr(C)]
struct IAsio {
    vtbl: *const IAsioVtbl,
}

type This = *mut IAsio;

#[repr(C)]
#[allow(dead_code)]
struct IAsioVtbl {
    query_interface: unsafe extern "system" fn(This, *const c_void, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(This) -> u32,
    release: unsafe extern "system" fn(This) -> u32,
    init: unsafe extern "system" fn(This, *mut c_void) -> i32,
    get_driver_name: unsafe extern "system" fn(This, *mut u8),
    get_driver_version: unsafe extern "system" fn(This) -> i32,
    get_error_message: unsafe extern "system" fn(This, *mut u8),
    start: unsafe extern "system" fn(This) -> i32,
    stop: unsafe extern "system" fn(This) -> i32,
    get_channels: unsafe extern "system" fn(This, *mut i32, *mut i32) -> i32,
    get_latencies: unsafe extern "system" fn(This, *mut i32, *mut i32) -> i32,
    get_buffer_size: unsafe extern "system" fn(This, *mut i32, *mut i32, *mut i32, *mut i32) -> i32,
    can_sample_rate: unsafe extern "system" fn(This, f64) -> i32,
    get_sample_rate: unsafe extern "system" fn(This, *mut f64) -> i32,
    set_sample_rate: unsafe extern "system" fn(This, f64) -> i32,
    get_clock_sources: unsafe extern "system" fn(This, *mut c_void, *mut i32) -> i32,
    set_clock_source: unsafe extern "system" fn(This, i32) -> i32,
    get_sample_position: unsafe extern "system" fn(This, *mut i64, *mut i64) -> i32,
    get_channel_info: unsafe extern "system" fn(This, *mut ChannelInfo) -> i32,
    create_buffers: unsafe extern "system" fn(This, *mut BufferInfo, i32, i32, *const Callbacks) -> i32,
    dispose_buffers: unsafe extern "system" fn(This) -> i32,
    control_panel: unsafe extern "system" fn(This) -> i32,
    future: unsafe extern "system" fn(This, i32, *mut c_void) -> i32,
    output_ready: unsafe extern "system" fn(This) -> i32,
}

#[repr(C)]
struct ChannelInfo {
    channel: i32,
    is_input: i32,
    is_active: i32,
    group: i32,
    sample_type: i32,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BufferInfo {
    is_input: i32,
    channel: i32,
    buffers: [*mut c_void; 2],
}

#[repr(C)]
#[allow(dead_code)]
#[derive(Clone, Copy, Default)]
struct ClockSource {
    index: i32,
    associated_channel: i32,
    associated_group: i32,
    is_current: i32,
    name: [u8; 32],
}

/// ASE_NoClock: the driver has no clock for the rate it was asked to run at.
const ASE_NO_CLOCK: i32 = -995;

#[repr(C)]
struct Callbacks {
    buffer_switch: extern "C" fn(i32, i32),
    sample_rate_changed: extern "C" fn(f64),
    message: extern "C" fn(i32, i32, *mut c_void, *mut f64) -> i32,
    buffer_switch_time_info: extern "C" fn(*mut c_void, i32, i32) -> *mut c_void,
}

static CALLBACKS: Callbacks = Callbacks {
    buffer_switch,
    sample_rate_changed,
    message: asio_message,
    buffer_switch_time_info,
};

struct CbState {
    driver: This,
    bufs: Vec<BufferInfo>,
    in_types: Vec<i32>,
    out_types: Vec<i32>,
    block: usize,
    scratch_in: Vec<Vec<f32>>,
    scratch_out: Vec<Vec<f32>>,
    in_ptrs: Vec<*const f32>,
    out_ptrs: Vec<*mut f32>,
    runtime: Arc<Mutex<AudioRuntime>>,
    post_output: bool,
    route: CallbackRoute,
}

enum CallbackRoute {
    Direct,
    Capture(bridge::Writer),
    Playback(bridge::Reader),
}

#[derive(Clone, Copy, PartialEq)]
pub enum Use {
    Duplex,
    Capture,
    Playback,
}

static STATE: AtomicPtr<CbState> = AtomicPtr::new(null_mut());
static RESET: AtomicBool = AtomicBool::new(false);
static LATENCY_CHANGED: AtomicBool = AtomicBool::new(false);

pub fn reset_requested() -> bool {
    RESET.swap(false, Ordering::Relaxed)
}

/// Chooses the ASIO buffer size. An explicit supported choice is honored; otherwise a
/// driver-preferred buffer is halved (to the largest supported size at or below half, but not
/// below 64 samples) so the default path cuts buffer latency in half without going below a
/// safe floor. Returns (block, auto_reduced, preferred).
fn choose_block(requested: u32, bmin: i32, bpref: i32, blocks: &[u32]) -> (usize, bool, u32) {
    let preferred = bpref.max(1) as u32;
    if requested > 0 {
        if blocks.contains(&requested) {
            return (requested as usize, false, preferred);
        }
        return (preferred as usize, false, preferred);
    }
    let floor = (bmin.max(1) as u32).max(64);
    let half = preferred / 2;
    if let Some(&b) = blocks.iter().filter(|&&b| b >= floor && b <= half).max() {
        if b < preferred {
            return (b as usize, true, preferred);
        }
    }
    (preferred as usize, false, preferred)
}

/// ASIO sample type for 32-bit float, little endian.
const ASIO_FLOAT32_LSB: i32 = 19;

/// Prepares the channel pointers and runs one driver callback block.
///
/// # Safety
/// `half` must select buffers the driver has made valid, and every non-null buffer must
/// hold `n` samples of the channel's declared type.
unsafe fn process_block(st: &mut CbState, half: usize, n: usize, callback_time: Option<Instant>) {
    let n_in = st.in_types.len();
    if matches!(st.route, CallbackRoute::Direct) {
        // On the direct route float32 inputs are read straight from the driver's buffer
        // and float32 outputs rendered straight into it: no scratch copy or conversion.
        for i in 0..n_in {
            let src = st.bufs[i].buffers[half] as *const u8;
            if src.is_null() {
                st.scratch_in[i][..n].fill(0.0);
                st.in_ptrs[i] = st.scratch_in[i].as_ptr();
            } else if st.in_types[i] == ASIO_FLOAT32_LSB {
                st.in_ptrs[i] = src as *const f32;
            } else {
                read_samples(st.in_types[i], src, &mut st.scratch_in[i][..n]);
                st.in_ptrs[i] = st.scratch_in[i].as_ptr();
            }
        }
    } else {
        // Mixed routes need contiguous host buffers for the bridge.
        for i in 0..n_in {
            let src = st.bufs[i].buffers[half] as *const u8;
            if src.is_null() {
                st.scratch_in[i][..n].fill(0.0);
            } else {
                read_samples(st.in_types[i], src, &mut st.scratch_in[i][..n]);
            }
        }
    }
    if let CallbackRoute::Capture(writer) = &mut st.route {
        writer.write(n, callback_time.expect("capture route timestamp"), |f, ch| st.scratch_in[ch][f]);
        return;
    }
    if let CallbackRoute::Playback(reader) = &mut st.route {
        reader.read(&mut st.scratch_in, n, callback_time.expect("playback route timestamp"));
    }
    let n_out = st.out_types.len();
    for k in 0..n_out {
        let dst = st.bufs[n_in + k].buffers[half] as *mut u8;
        // Never render in place of an input buffer that the graph may still read later.
        let direct_dst = !dst.is_null()
            && st.out_types[k] == ASIO_FLOAT32_LSB
            && st.in_ptrs.iter().all(|&p| p as *const u8 != dst);
        st.out_ptrs[k] = if direct_dst { dst as *mut f32 } else { st.scratch_out[k].as_mut_ptr() };
    }
    match st.runtime.try_lock() {
        Ok(mut rt) => rt.process(&st.in_ptrs, &st.out_ptrs, n),
        Err(_) => {
            for k in 0..n_out {
                std::slice::from_raw_parts_mut(st.out_ptrs[k], n).fill(0.0);
            }
        }
    }
    for k in 0..n_out {
        let dst = st.bufs[n_in + k].buffers[half] as *mut u8;
        if dst.is_null() || (st.out_types[k] == ASIO_FLOAT32_LSB && st.out_ptrs[k] as *mut u8 == dst) {
            continue;
        }
        write_samples(st.out_types[k], &st.scratch_out[k][..n], dst);
    }
}

extern "C" fn buffer_switch(index: i32, _direct: i32) {
    let p = STATE.load(Ordering::Acquire);
    if p.is_null() {
        return;
    }
    rt::enter_audio_thread();
    let st = unsafe { &mut *p };
    let half = (index & 1) as usize;
    let n = st.block;
    let callback_time = if matches!(st.route, CallbackRoute::Direct) { None } else { Some(Instant::now()) };
    unsafe { process_block(st, half, n, callback_time) };
    if st.post_output {
        unsafe { ((*(*st.driver).vtbl).output_ready)(st.driver) };
    }
}

extern "C" fn buffer_switch_time_info(params: *mut c_void, index: i32, direct: i32) -> *mut c_void {
    buffer_switch(index, direct);
    params
}

/// The original's sampleRateDidChange callback (0x1401adc20) is an empty function: a driver that
/// changes rate also sends a reset request, and that is what restarts the device.
extern "C" fn sample_rate_changed(_rate: f64) {}

/// The original's asioMessage switch (0x1400a78b0, jump table 0x1400a7900).
extern "C" fn asio_message(selector: i32, value: i32, _msg: *mut c_void, _opt: *mut f64) -> i32 {
    const SELECTOR_SUPPORTED: i32 = 1;
    const ENGINE_VERSION: i32 = 2;
    const RESET_REQUEST: i32 = 3;
    const BUFFER_SIZE_CHANGE: i32 = 4;
    const RESYNC_REQUEST: i32 = 5;
    const LATENCIES_CHANGED: i32 = 6;
    const SUPPORTS_INPUT_MONITOR: i32 = 9;
    match selector {
        SELECTOR_SUPPORTED => matches!(value, ENGINE_VERSION | RESET_REQUEST | RESYNC_REQUEST | LATENCIES_CHANGED | SUPPORTS_INPUT_MONITOR) as i32,
        ENGINE_VERSION => 2,
        // The main window restarts the device half a second after the last of these (0x1400a7920).
        RESET_REQUEST | BUFFER_SIZE_CHANGE | RESYNC_REQUEST => {
            RESET.store(true, Ordering::Relaxed);
            1
        }
        LATENCIES_CHANGED => {
            LATENCY_CHANGED.store(true, Ordering::Relaxed);
            1
        }
        _ => 0,
    }
}

unsafe fn read_samples(ty: i32, src: *const u8, dst: &mut [f32]) {
    let n = dst.len();
    let rd32 = |i: usize, be: bool| {
        let v = (src as *const i32).add(i).read_unaligned();
        if be { i32::from_be(v) } else { v }
    };
    match ty {
        19 => std::ptr::copy_nonoverlapping(src as *const f32, dst.as_mut_ptr(), n),
        3 => (0..n).for_each(|i| dst[i] = f32::from_bits(rd32(i, true) as u32)),
        18 | 2 => (0..n).for_each(|i| dst[i] = rd32(i, ty == 2) as f32 * (1.0 / 2147483648.0)),
        16 | 0 => (0..n).for_each(|i| {
            let v = (src as *const i16).add(i).read_unaligned();
            dst[i] = if ty == 0 { i16::from_be(v) } else { v } as f32 * (1.0 / 32768.0)
        }),
        17 | 1 => (0..n).for_each(|i| {
            let p = src.add(i * 3);
            let (a, b, c) = if ty == 1 { (*p.add(2), *p.add(1), *p) } else { (*p, *p.add(1), *p.add(2)) };
            let v = ((a as i32) | (b as i32) << 8 | (c as i32) << 16) << 8 >> 8;
            dst[i] = v as f32 * (1.0 / 8388608.0)
        }),
        20 | 4 => (0..n).for_each(|i| {
            let v = (src as *const u64).add(i).read_unaligned();
            dst[i] = f64::from_bits(if ty == 4 { u64::from_be(v) } else { v }) as f32
        }),
        24..=27 | 8..=11 => {
            let shift = [15, 17, 19, 23][(ty & 3) as usize];
            let scale = 1.0 / (1u32 << shift) as f32;
            (0..n).for_each(|i| dst[i] = rd32(i, ty < 16) as f32 * scale)
        }
        _ => dst.fill(0.0),
    }
}

unsafe fn write_samples(ty: i32, src: &[f32], dst: *mut u8) {
    let n = src.len();
    let wr32 = |i: usize, v: i32, be: bool| (dst as *mut i32).add(i).write_unaligned(if be { v.to_be() } else { v });
    match ty {
        19 => std::ptr::copy_nonoverlapping(src.as_ptr(), dst as *mut f32, n),
        3 => (0..n).for_each(|i| wr32(i, src[i].to_bits() as i32, true)),
        18 | 2 => (0..n).for_each(|i| wr32(i, (src[i].clamp(-1.0, 1.0) as f64 * 2147483647.0) as i32, ty == 2)),
        16 | 0 => (0..n).for_each(|i| {
            let v = (src[i].clamp(-1.0, 1.0) * 32767.0) as i16;
            (dst as *mut i16).add(i).write_unaligned(if ty == 0 { v.to_be() } else { v })
        }),
        17 | 1 => (0..n).for_each(|i| {
            let v = (src[i].clamp(-1.0, 1.0) * 8388607.0) as i32;
            let p = dst.add(i * 3);
            let b = [v as u8, (v >> 8) as u8, (v >> 16) as u8];
            let b = if ty == 1 { [b[2], b[1], b[0]] } else { b };
            std::ptr::copy_nonoverlapping(b.as_ptr(), p, 3);
        }),
        20 | 4 => (0..n).for_each(|i| {
            let v = (src[i] as f64).to_bits();
            (dst as *mut u64).add(i).write_unaligned(if ty == 4 { v.to_be() } else { v })
        }),
        24..=27 | 8..=11 => {
            let shift = [15, 17, 19, 23][(ty & 3) as usize];
            let scale = ((1u32 << shift) - 1) as f32;
            (0..n).for_each(|i| wr32(i, (src[i].clamp(-1.0, 1.0) * scale) as i32, ty < 16))
        }
        _ => {}
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).trim().to_string()
}

/// Installed ASIO drivers: (name, CLSID).
pub fn list_drivers() -> Vec<(String, String)> {
    use windows_sys::Win32::System::Registry::*;
    let mut out = Vec::new();
    unsafe {
        let mut key: HKEY = null_mut();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, wide("SOFTWARE\\ASIO").as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return out;
        }
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(key, i, name.as_mut_ptr(), &mut len, null(), null_mut(), null_mut(), null_mut()) != 0 {
                break;
            }
            let name = String::from_utf16_lossy(&name[..len as usize]);
            let mut buf = [0u16; 128];
            let mut size = (buf.len() * 2) as u32;
            let sub = wide(&name);
            if RegGetValueW(key, sub.as_ptr(), wide("CLSID").as_ptr(), RRF_RT_REG_SZ, null_mut(), buf.as_mut_ptr() as *mut c_void, &mut size) == 0 {
                let clsid = String::from_utf16_lossy(&buf[..(size as usize / 2).saturating_sub(1)]);
                out.push((name, clsid));
            }
        }
        RegCloseKey(key);
    }
    out
}

pub struct AsioDevice {
    driver: This,
    state: Option<Box<CbState>>,
    running: bool,
}

impl AsioDevice {
    unsafe fn vt(&self) -> &IAsioVtbl {
        &*(*self.driver).vtbl
    }

    pub fn open(cfg: &AudioConfig, usage: Use, hwnd: isize, runtime: Arc<Mutex<AudioRuntime>>) -> Result<(AsioDevice, DeviceInfo), String> {
        use windows_sys::core::GUID;
        use windows_sys::Win32::System::Com::*;
        let drivers = list_drivers();
        let selected = if usage == Use::Capture { &cfg.input_device } else { &cfg.device };
        let driver = drivers.iter().find(|(n, _)| n == selected);
        let (name, clsid_text) = if selected.is_empty() || usage == Use::Duplex {
            driver.or(drivers.first()).ok_or("No ASIO drivers are installed.")?
        } else {
            driver.ok_or_else(|| format!("ASIO driver \"{selected}\" is unavailable."))?
        }.clone();
        unsafe {
            CoInitializeEx(null(), COINIT_APARTMENTTHREADED as _);
            let mut clsid = GUID { data1: 0, data2: 0, data3: 0, data4: [0; 8] };
            if CLSIDFromString(wide(&clsid_text).as_ptr(), &mut clsid) < 0 {
                return Err(format!("The ASIO driver \"{name}\" has a bad CLSID."));
            }
            let mut obj: *mut c_void = null_mut();
            // ASIO drivers use their CLSID as the interface id too.
            let hr = CoCreateInstance(&clsid, null_mut(), CLSCTX_INPROC_SERVER, &clsid, &mut obj);
            if hr < 0 || obj.is_null() {
                return Err(format!("Could not load the ASIO driver \"{name}\" (error {hr:#x})."));
            }
            let mut dev = AsioDevice { driver: obj as This, state: None, running: false };
            let vt = dev.vt();
            if (vt.init)(dev.driver, hwnd as *mut c_void) == 0 {
                let mut msg = [0u8; 128];
                (vt.get_error_message)(dev.driver, msg.as_mut_ptr());
                return Err(format!("The ASIO driver \"{name}\" failed to start: {}", cstr(&msg)));
            }
            let (mut ni, mut no) = (0i32, 0i32);
            (vt.get_channels)(dev.driver, &mut ni, &mut no);
            let (mut bmin, mut bmax, mut bpref, mut gran) = (0, 0, 0, 0);
            (vt.get_buffer_size)(dev.driver, &mut bmin, &mut bmax, &mut bpref, &mut gran);
            let rates: Vec<f64> = [44100.0, 48000.0, 88200.0, 96000.0, 176400.0, 192000.0]
                .into_iter()
                .filter(|&r| (vt.can_sample_rate)(dev.driver, r) == 0)
                .collect();
            // As the original's open (0x1400a4440): with several clock sources and none in use,
            // select the first and give the driver 20 ms.
            let mut clocks = [ClockSource::default(); 32];
            let mut n_clocks = clocks.len() as i32;
            if (vt.get_clock_sources)(dev.driver, clocks.as_mut_ptr() as *mut c_void, &mut n_clocks) != 0 {
                n_clocks = 0;
            }
            let clocks = &clocks[..n_clocks.clamp(0, 32) as usize];
            if clocks.len() > 1 && !clocks.iter().any(|c| c.is_current != 0) {
                (vt.set_clock_source)(dev.driver, clocks[0].index);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let mut sr = 0.0f64;
            (vt.get_sample_rate)(dev.driver, &mut sr);
            // Only ask for a rate the driver isn't already running at (0x1400a4440): some drivers
            // re-clock and send a reset request on every rate call, which would restart the device
            // again and again.
            if cfg.sample_rate > 0.0 && rates.contains(&cfg.sample_rate) && sr != cfg.sample_rate {
                if (vt.set_sample_rate)(dev.driver, cfg.sample_rate) == ASE_NO_CLOCK && !clocks.is_empty() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    (vt.set_clock_source)(dev.driver, clocks[0].index);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    (vt.set_sample_rate)(dev.driver, cfg.sample_rate);
                }
                (vt.get_sample_rate)(dev.driver, &mut sr);
            }
            if sr <= 0.0 {
                sr = 44100.0;
            }
            let mut blocks: Vec<u32> = Vec::new();
            if gran == -1 {
                let mut b = bmin.max(1);
                while b <= bmax && blocks.len() < 32 {
                    blocks.push(b as u32);
                    b *= 2;
                }
            } else if gran > 0 {
                let mut b = bmin;
                while b <= bmax && blocks.len() < 64 {
                    blocks.push(b as u32);
                    b += gran;
                }
            }
            if !blocks.contains(&(bpref as u32)) {
                blocks.push(bpref as u32);
                blocks.sort();
            }
            let (block, low_latency_buffer, preferred_block) = choose_block(cfg.buffer_size, bmin, bpref, &blocks);
            let chan_name = |input: bool, ch: i32| {
                let mut ci = ChannelInfo { channel: ch, is_input: input as i32, is_active: 0, group: 0, sample_type: 0, name: [0; 32] };
                (vt.get_channel_info)(dev.driver, &mut ci);
                (cstr(&ci.name), ci.sample_type)
            };
            let in_names: Vec<String> = (0..ni).map(|c| chan_name(true, c).0).collect();
            let out_names: Vec<String> = (0..no).map(|c| chan_name(false, c).0).collect();
            let pick = |want: &[u32], total: i32| -> Vec<u32> {
                let v: Vec<u32> = want.iter().copied().filter(|&c| (c as i32) < total).collect();
                if v.is_empty() && want.is_empty() { Vec::new() } else if v.is_empty() { (0..total.min(2) as u32).collect() } else { v }
            };
            let active_ins = if usage == Use::Playback { Vec::new() } else { pick(&cfg.input_channels, ni) };
            let active_outs = if usage == Use::Capture { Vec::new() } else { pick(&cfg.output_channels, no) };
            if usage == Use::Capture && ni <= 0 || usage == Use::Playback && no <= 0 {
                return Err(format!("The ASIO driver \"{name}\" has no channels in the selected direction."));
            }
            // ASIO needs at least one hardware buffer to clock callbacks even when all
            // channels on its side of a mixed route are unchecked.
            let hw_ins = if usage == Use::Capture && active_ins.is_empty() { &[0][..] } else { &active_ins };
            let hw_outs = if usage == Use::Playback && active_outs.is_empty() { &[0][..] } else { &active_outs };
            let mut bufs: Vec<BufferInfo> = hw_ins
                .iter()
                .map(|&c| BufferInfo { is_input: 1, channel: c as i32, buffers: [null_mut(); 2] })
                .chain(hw_outs.iter().map(|&c| BufferInfo { is_input: 0, channel: c as i32, buffers: [null_mut(); 2] }))
                .collect();
            if bufs.is_empty() {
                return Err("Choose at least one ASIO channel.".into());
            }
            let in_types: Vec<i32> = hw_ins.iter().map(|&c| chan_name(true, c as i32).1).collect();
            let out_types: Vec<i32> = hw_outs.iter().map(|&c| chan_name(false, c as i32).1).collect();
            let mut scratch_in: Vec<Vec<f32>> = vec![vec![0.0; block]; hw_ins.len()];
            let mut scratch_out: Vec<Vec<f32>> = vec![vec![0.0; block]; hw_outs.len()];
            for b in scratch_in.iter().chain(scratch_out.iter()) {
                rt::lock_slice(b);
            }
            let in_ptrs = scratch_in.iter_mut().map(|b| b.as_ptr()).collect();
            let out_ptrs = scratch_out.iter_mut().map(|b| b.as_mut_ptr()).collect();
            if (vt.create_buffers)(dev.driver, bufs.as_mut_ptr(), bufs.len() as i32, block as i32, &CALLBACKS) != 0 {
                return Err(format!("The ASIO driver \"{name}\" could not create {block}-sample buffers."));
            }
            let (mut il, mut ol) = (0, 0);
            (vt.get_latencies)(dev.driver, &mut il, &mut ol);
            let post_output = !hw_outs.is_empty() && (vt.output_ready)(dev.driver) == 0;
            dev.state = Some(Box::new(CbState {
                driver: dev.driver,
                bufs,
                in_types,
                out_types,
                block,
                scratch_in,
                scratch_out,
                in_ptrs,
                out_ptrs,
                runtime,
                post_output,
                route: CallbackRoute::Direct,
            }));
            let info = DeviceInfo {
                name,
                backend: "ASIO".into(),
                sample_rate: sr,
                block,
                in_names,
                out_names,
                active_ins,
                active_outs,
                rates,
                blocks,
                in_latency: il.max(0) as u32,
                out_latency: ol.max(0) as u32,
                preferred_block,
                low_latency_buffer,
                mixed: None,
            };
            Ok((dev, info))
        }
    }

    pub fn capture_to(&mut self, writer: bridge::Writer) {
        self.state.as_mut().unwrap().route = CallbackRoute::Capture(writer);
    }

    pub fn render_from(&mut self, reader: bridge::Reader, channels: usize) {
        let st = self.state.as_mut().unwrap();
        st.scratch_in = vec![vec![0.0; st.block]; channels];
        for b in &st.scratch_in {
            rt::lock_slice(b);
        }
        st.in_ptrs = st.scratch_in.iter().map(|ch| ch.as_ptr()).collect();
        st.route = CallbackRoute::Playback(reader);
    }

    pub fn start(&mut self) -> Result<(), String> {
        let Some(st) = self.state.as_mut() else { return Err("ASIO buffers missing".into()) };
        RESET.store(false, Ordering::Relaxed);
        STATE.store(&mut **st as *mut CbState, Ordering::Release);
        let r = unsafe { (self.vt().start)(self.driver) };
        if r != 0 {
            STATE.store(null_mut(), Ordering::Release);
            return Err(format!("The ASIO driver refused to start (error {r})."));
        }
        self.running = true;
        Ok(())
    }

    pub fn control_panel(&self) {
        unsafe { (self.vt().control_panel)(self.driver) };
    }

    /// Query the driver on the UI thread after its callback reports a change.
    pub fn updated_latencies(&self) -> Option<(u32, u32)> {
        if !LATENCY_CHANGED.swap(false, Ordering::Relaxed) {
            return None;
        }
        let (mut input, mut output) = (0, 0);
        let result = unsafe { (self.vt().get_latencies)(self.driver, &mut input, &mut output) };
        (result == 0).then_some((input.max(0) as u32, output.max(0) as u32))
    }
}

impl Drop for AsioDevice {
    fn drop(&mut self) {
        unsafe {
            let vt = self.vt();
            if self.running {
                (vt.stop)(self.driver);
            }
            STATE.store(null_mut(), Ordering::Release);
            if self.state.is_some() {
                (vt.dispose_buffers)(self.driver);
            }
            (vt.release)(self.driver);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::bridge::Timing;
    use crate::engine::{Engine, GraphDesc, NodeCell, NodeDesc, Plan, ProcessArgs, Processor, StepKind};
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    struct SilentProc {
        calls: Arc<AtomicUsize>,
    }

    impl Processor for SilentProc {
        fn prepare(&mut self, _: f64, _: usize) {}
        fn process(&mut self, a: &ProcessArgs) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            for i in 0..a.outputs.len() {
                a.output(i).fill(0.0);
            }
        }
    }

    fn loopback_engine(frames: usize) -> Engine {
        let node = |id: u32, kind: StepKind| NodeDesc {
            cell: NodeCell::new(id, None), kind, ins: 0, outs: 0, midi_channel: 0, osc_midi: 0, has_osc_midi: false,
        };
        let g = GraphDesc {
            nodes: vec![node(0, StepKind::AudioIn), node(1, StepKind::AudioOut)],
            conns: vec![(0, 0, 1, 0)],
            ..Default::default()
        };
        let mut engine = Engine::new();
        engine.set_plan(Plan::build(&g, frames, 1, 1));
        engine
    }

    fn fake_state(engine: &Engine, bufs: Vec<BufferInfo>, in_types: Vec<i32>, out_types: Vec<i32>, block: usize) -> Box<CbState> {
        let scratch_in = vec![vec![777.0f32; block]; in_types.len()];
        let mut scratch_out = vec![vec![-777.0f32; block]; out_types.len()];
        let in_ptrs = scratch_in.iter().map(|b| b.as_ptr()).collect();
        let out_ptrs = scratch_out.iter_mut().map(|b| b.as_mut_ptr()).collect();
        Box::new(CbState {
            driver: null_mut(),
            bufs,
            in_types,
            out_types,
            block,
            scratch_in,
            scratch_out,
            in_ptrs,
            out_ptrs,
            runtime: engine.runtime.clone(),
            post_output: false,
            route: CallbackRoute::Direct,
        })
    }

    #[test]
    #[ignore = "requires the MOTU M Series ASIO driver (or set LIVE_ASIO_DRIVER)"]
    fn live_asio_default_uses_the_low_latency_block_and_runs_silence() {
        let name = std::env::var("LIVE_ASIO_DRIVER").unwrap_or_else(|_| "MOTU M Series".into());
        if !list_drivers().iter().any(|(n, _)| n == &name) {
            return;
        }
        let mut cfg = AudioConfig::default();
        cfg.set_systems(true, true);
        cfg.device = name.clone();
        cfg.sample_rate = 48000.0;
        cfg.buffer_size = 0;
        let mut engine = Engine::new();
        let info = engine.open(&cfg, 0).expect("open ASIO driver");
        eprintln!(
            "ASIO {name}: {} Hz, block {}, driver preferred {}, low-latency={}, reported in/out {} / {} samples",
            info.sample_rate, info.block, info.preferred_block, info.low_latency_buffer, info.in_latency, info.out_latency
        );
        assert!(info.block > 0 && info.preferred_block >= info.block as u32);
        let calls = Arc::new(AtomicUsize::new(0));
        if !info.active_ins.is_empty() && !info.active_outs.is_empty() {
            // Exercise the zero-copy input/output plan against the real driver with silence.
            let proc_node = NodeDesc {
                cell: NodeCell::new(2, Some(Box::new(SilentProc { calls: calls.clone() }))),
                kind: StepKind::Proc,
                ins: 1,
                outs: 1,
                midi_channel: 0,
                osc_midi: 0,
                has_osc_midi: false,
            };
            let io = |id, kind| NodeDesc {
                cell: NodeCell::new(id, None),
                kind,
                ins: 0,
                outs: 0,
                midi_channel: 0,
                osc_midi: 0,
                has_osc_midi: false,
            };
            let g = GraphDesc {
                nodes: vec![io(1, StepKind::AudioIn), proc_node, io(3, StepKind::AudioOut)],
                conns: vec![(1, 0, 2, 0), (2, 0, 3, 0)],
                ..Default::default()
            };
            engine.set_plan(Plan::build(&g, info.block, info.active_ins.len(), info.active_outs.len()));
        }
        engine.start().expect("start ASIO driver");
        let before = engine.shared.callbacks.load(Ordering::Relaxed);
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while Instant::now() < deadline && engine.shared.callbacks.load(Ordering::Relaxed) < before + 20 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let got = engine.shared.callbacks.load(Ordering::Relaxed);
        engine.close();
        assert!(got >= before + 20, "only {} ASIO callbacks arrived", got - before);
        assert!(calls.load(Ordering::Relaxed) > 0, "the plan did not process the driver's buffers");
        // Reopening with an explicit buffer keeps that exact choice.
        cfg.buffer_size = 512;
        let info = engine.open(&cfg, 0).expect("reopen ASIO explicitly");
        assert_eq!(info.block, 512);
        assert!(!info.low_latency_buffer);
        engine.close();
    }

    #[test]
    fn low_latency_default_halves_the_asio_buffer_and_explicit_choices_are_kept() {
        let blocks = [64, 128, 256, 512, 1024];
        // Default (0): largest supported block at or below half the 512 driver preferred buffer.
        assert_eq!(choose_block(0, 64, 512, &blocks), (256, true, 512));
        assert_eq!(choose_block(0, 64, 1024, &blocks), (512, true, 1024));
        // Never drops below the 64-sample floor.
        assert_eq!(choose_block(0, 32, 64, &[32, 64]), (64, false, 64));
        assert_eq!(choose_block(0, 32, 128, &[32, 64, 128]), (64, true, 128));
        // An explicit buffer is never treated as an automatic reduction, even below preferred.
        assert_eq!(choose_block(128, 64, 512, &blocks), (128, false, 512));
        assert_eq!(choose_block(999, 64, 512, &blocks), (512, false, 512));
        // A non-power-of-two driver grid still halves at or below the target.
        assert_eq!(choose_block(0, 96, 960, &[96, 192, 288, 480, 960]), (480, true, 960));
    }

    #[test]
    fn driver_messages_are_answered_like_the_original() {
        let msg = |sel: i32, val: i32| asio_message(sel, val, null_mut(), null_mut());
        RESET.store(false, Ordering::Relaxed);
        let supported: Vec<i32> = (1..=12).filter(|&v| msg(1, v) == 1).collect();
        assert_eq!(supported, vec![2, 3, 5, 6, 9]);
        assert_eq!(msg(2, 0), 2);
        for sel in [3, 4, 5] {
            assert_eq!(msg(sel, 0), 1);
            assert!(reset_requested(), "selector {sel} asks for a restart");
        }
        assert_eq!(msg(6, 0), 1);
        assert_eq!((msg(7, 0), msg(8, 0)), (0, 0));
        sample_rate_changed(44100.0);
        assert!(!reset_requested(), "a bare rate change notice restarts nothing");
    }

    #[test]
    fn sample_conversions_round_trip_for_every_supported_asio_type() {
        let block = 8;
        let source = [0.0f32, 0.25, -0.25, 0.5, -0.5, 0.125, -0.125, 1.0];
        let width = |ty: i32| match ty {
            16 | 0 => 2,
            17 | 1 => 3,
            18 | 2 | 19 | 3 | 8..=11 | 24..=27 => 4,
            20 | 4 => 8,
            _ => 0,
        };
        for ty in [19, 3, 16, 0, 17, 1, 18, 2, 20, 4, 8, 9, 10, 11, 24, 25, 26, 27] {
            let mut bytes = vec![0xA5u8; block * width(ty)];
            unsafe { write_samples(ty, &source, bytes.as_mut_ptr()) };
            let mut got = [0.0f32; 8];
            unsafe { read_samples(ty, bytes.as_ptr(), &mut got) };
            for (wrote, read) in source.iter().zip(got) {
                assert!((wrote - read).abs() < 2.0 / 32768.0, "type {ty}: wrote {wrote}, read {read}");
            }
        }
        // An unknown driver type is silence, not stale memory.
        let mut got = [9.0f32; 4];
        unsafe { read_samples(99, [1u8; 16].as_ptr(), &mut got) };
        assert_eq!(got, [0.0; 4]);
    }

    #[test]
    fn direct_float32_callback_renders_through_driver_buffers_without_scratch_copies() {
        let block = 16;
        let engine = loopback_engine(block);
        let input: Vec<f32> = (0..block).map(|i| i as f32 * 0.01).collect();
        let mut output = vec![-1.0f32; block];
        let bufs = vec![
            BufferInfo { is_input: 1, channel: 0, buffers: [input.as_ptr() as *mut c_void, null_mut()] },
            BufferInfo { is_input: 0, channel: 0, buffers: [output.as_mut_ptr() as *mut c_void, null_mut()] },
        ];
        let mut st = fake_state(&engine, bufs, vec![ASIO_FLOAT32_LSB], vec![ASIO_FLOAT32_LSB], block);
        unsafe { process_block(&mut st, 0, block, None) };
        assert_eq!(output, input);
        assert_eq!(st.in_ptrs[0], input.as_ptr());
        assert_eq!(st.out_ptrs[0], output.as_mut_ptr());
        assert!(st.scratch_in.iter().flatten().all(|&v| v == 777.0), "float32 input was copied into the scratch buffer");
        assert!(st.scratch_out.iter().flatten().all(|&v| v == -777.0), "float32 output was copied through the scratch buffer");
    }

    #[test]
    fn direct_callback_does_not_render_over_an_input_buffer_that_aliases_an_output() {
        let block = 16;
        let engine = loopback_engine(block);
        let mut shared = vec![0.5f32; block];
        let ptr = shared.as_mut_ptr();
        let bufs = vec![
            BufferInfo { is_input: 1, channel: 0, buffers: [ptr as *mut c_void, null_mut()] },
            BufferInfo { is_input: 0, channel: 0, buffers: [ptr as *mut c_void, null_mut()] },
        ];
        let mut st = fake_state(&engine, bufs, vec![ASIO_FLOAT32_LSB], vec![ASIO_FLOAT32_LSB], block);
        unsafe { process_block(&mut st, 0, block, None) };
        assert!(shared.iter().all(|&v| v == 0.5));
        assert_eq!(st.in_ptrs[0], ptr as *const f32);
        assert_ne!(st.out_ptrs[0], ptr);
        assert!(st.scratch_out[0].iter().all(|&v| v == 0.5));
    }

    #[test]
    fn playback_route_still_fills_float32_output_buffers_directly() {
        let block = 16;
        let t = Instant::now();
        let timing = Timing::new(48000.0, 0, 48000.0, 0);
        let (mut writer, reader) = bridge::connect(1, 48000.0, block, timing);
        // Keep the capture side fed at the same 48 kHz clock while the ASIO side renders.
        for i in 0..24 {
            writer.write(block, t + Duration::from_millis(i * 2), |_, _| 0.25);
        }
        let engine = loopback_engine(block);
        let mut output = vec![-1.0f32; block];
        let bufs = vec![BufferInfo { is_input: 0, channel: 0, buffers: [output.as_mut_ptr() as *mut c_void, null_mut()] }];
        let mut st = fake_state(&engine, bufs, Vec::new(), vec![ASIO_FLOAT32_LSB], block);
        st.scratch_in = vec![vec![0.0; block]];
        st.in_ptrs = st.scratch_in.iter().map(|b| b.as_ptr()).collect();
        st.route = CallbackRoute::Playback(reader);
        // The graph has no hardware input on this route, so the bridge feeds its scratch input.
        // Run past the bridge's 2 ms fade-in before checking that the output is steady.
        for i in 0..12 {
            writer.write(block, t + Duration::from_millis(48 + i * 2), |_, _| 0.25);
            unsafe { process_block(&mut st, 0, block, Some(t + Duration::from_millis(25 + i))) };
        }
        assert!(output.iter().all(|&v| v == 0.25), "playback route output was {output:?}");
        assert!(st.scratch_out[0].iter().all(|&v| v == -777.0));
        assert_eq!(st.out_ptrs[0], output.as_mut_ptr());
    }

    #[test]
    fn non_float32_callback_converts_through_scratch() {
        let block = 16;
        let engine = loopback_engine(block);
        let input: Vec<i16> = (0..block).map(|i| (i as i16 - 8) * 2000).collect();
        let mut output = vec![0i16; block];
        let bufs = vec![
            BufferInfo { is_input: 1, channel: 0, buffers: [input.as_ptr() as *mut c_void, null_mut()] },
            BufferInfo { is_input: 0, channel: 0, buffers: [output.as_mut_ptr() as *mut c_void, null_mut()] },
        ];
        let mut st = fake_state(&engine, bufs, vec![16], vec![16], block);
        unsafe { process_block(&mut st, 0, block, None) };
        for (wrote, read) in input.iter().zip(&output) {
            assert!((*wrote - *read).abs() <= 2, "wrote {wrote}, read {read}");
        }
        assert_ne!(st.scratch_in[0][0], 777.0);
        assert_ne!(st.scratch_out[0][0], -777.0);
    }
}
