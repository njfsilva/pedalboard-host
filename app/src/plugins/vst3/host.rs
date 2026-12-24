//! Objects the host hands to VST3 plugins: the host context (which also makes the messages a
//! plugin's two halves use to talk), the edit handler, the editor frame, memory streams, and the
//! preallocated parameter and event lists used inside the audio callback.

use super::com::*;
use crate::plugins::editor::resize_for_plugin;
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard};

fn is(iid: *const Tuid, want: &Tuid) -> bool {
    !iid.is_null() && unsafe { *iid == *want }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reference counting for objects the host owns outright.
unsafe extern "system" fn no_ref(_this: *mut c_void) -> u32 {
    1
}

unsafe fn self_qi(this: *mut c_void, iid: *const Tuid, obj: *mut *mut c_void, own: &Tuid) -> TResult {
    if obj.is_null() {
        return INVALID_ARG;
    }
    if is(iid, &IID_FUNKNOWN) || is(iid, own) {
        *obj = this;
        return OK;
    }
    *obj = null_mut();
    NO_INTERFACE
}

/// queryInterface, addRef and release for a heap object with a `refs` counter.
macro_rules! com_object {
    ($t:ident, $qi:ident, $add:ident, $rel:ident, $iid:expr) => {
        unsafe extern "system" fn $qi(this: *mut c_void, iid: *const Tuid, obj: *mut *mut c_void) -> TResult {
            let r = self_qi(this, iid, obj, &$iid);
            if r == OK {
                $add(this);
            }
            r
        }
        unsafe extern "system" fn $add(this: *mut c_void) -> u32 {
            (*(this as *const $t)).refs.fetch_add(1, Relaxed) + 1
        }
        unsafe extern "system" fn $rel(this: *mut c_void) -> u32 {
            let left = (*(this as *const $t)).refs.fetch_sub(1, AcqRel) - 1;
            if left == 0 {
                drop(Box::from_raw(this as *mut $t));
            }
            left
        }
    };
}

// ---- Host context -------------------------------------------------------------------------

#[repr(C)]
struct HostApp {
    vtbl: *const HostApplicationVtbl,
}

unsafe impl Sync for HostApp {}

static HOST_VTBL: HostApplicationVtbl = HostApplicationVtbl {
    query_interface: host_qi,
    add_ref: no_ref,
    release: no_ref,
    get_name: host_name,
    create_instance: host_create,
};

static HOST: HostApp = HostApp { vtbl: &HOST_VTBL };

/// The host context passed to the factory and to `initialize`.
pub fn host_context() -> *mut c_void {
    &HOST as *const HostApp as *mut c_void
}

unsafe extern "system" fn host_qi(this: *mut c_void, iid: *const Tuid, obj: *mut *mut c_void) -> TResult {
    self_qi(this, iid, obj, &IID_HOST_APPLICATION)
}

unsafe extern "system" fn host_name(_this: *mut c_void, name: *mut u16) -> TResult {
    write_wstr(name, 128, "Pedalboard Host");
    OK
}

unsafe extern "system" fn host_create(_this: *mut c_void, cid: *const Tuid, iid: *const Tuid, obj: *mut *mut c_void) -> TResult {
    if obj.is_null() {
        return INVALID_ARG;
    }
    *obj = null_mut();
    let made = if is(cid, &IID_MESSAGE) {
        new_message()
    } else if is(cid, &IID_ATTRIBUTE_LIST) {
        new_attributes()
    } else {
        return NO_INTERFACE;
    };
    let r = ((**(made as *const *const UnknownVtbl)).query_interface)(made, iid, obj);
    release(made);
    r
}

// ---- Messages between a plugin's processor and controller ----------------------------------

#[repr(C)]
struct Message {
    vtbl: *const MessageVtbl,
    refs: AtomicU32,
    id: Mutex<Option<CString>>,
    attrs: *mut c_void,
}

impl Drop for Message {
    fn drop(&mut self) {
        unsafe { release(self.attrs) };
    }
}

com_object!(Message, msg_qi, msg_add_ref, msg_release, IID_MESSAGE);

static MSG_VTBL: MessageVtbl = MessageVtbl {
    query_interface: msg_qi,
    add_ref: msg_add_ref,
    release: msg_release,
    get_message_id: msg_get_id,
    set_message_id: msg_set_id,
    get_attributes: msg_attributes,
};

fn new_message() -> *mut c_void {
    let m = Message { vtbl: &MSG_VTBL, refs: AtomicU32::new(1), id: Mutex::new(None), attrs: new_attributes() };
    Box::into_raw(Box::new(m)) as *mut c_void
}

unsafe extern "system" fn msg_get_id(this: *mut c_void) -> *const c_char {
    lock(&(*(this as *const Message)).id).as_ref().map_or(null(), |s| s.as_ptr())
}

unsafe extern "system" fn msg_set_id(this: *mut c_void, id: *const c_char) {
    let v = if id.is_null() { None } else { Some(CStr::from_ptr(id).to_owned()) };
    *lock(&(*(this as *const Message)).id) = v;
}

/// Borrowed, as the interface specifies: no reference is added.
unsafe extern "system" fn msg_attributes(this: *mut c_void) -> *mut c_void {
    (*(this as *const Message)).attrs
}

enum Attr {
    Int(i64),
    Float(f64),
    Str(Vec<u16>),
    Bin(Vec<u8>),
}

#[repr(C)]
struct Attributes {
    vtbl: *const AttributeListVtbl,
    refs: AtomicU32,
    map: Mutex<HashMap<Vec<u8>, Attr>>,
}

com_object!(Attributes, attr_qi, attr_add_ref, attr_release, IID_ATTRIBUTE_LIST);

static ATTR_VTBL: AttributeListVtbl = AttributeListVtbl {
    query_interface: attr_qi,
    add_ref: attr_add_ref,
    release: attr_release,
    set_int: attr_set_int,
    get_int: attr_get_int,
    set_float: attr_set_float,
    get_float: attr_get_float,
    set_string: attr_set_string,
    get_string: attr_get_string,
    set_binary: attr_set_binary,
    get_binary: attr_get_binary,
};

fn new_attributes() -> *mut c_void {
    let a = Attributes { vtbl: &ATTR_VTBL, refs: AtomicU32::new(1), map: Mutex::new(HashMap::new()) };
    Box::into_raw(Box::new(a)) as *mut c_void
}

unsafe fn attr_set(this: *mut c_void, id: *const c_char, v: Attr) -> TResult {
    if id.is_null() {
        return INVALID_ARG;
    }
    lock(&(*(this as *const Attributes)).map).insert(CStr::from_ptr(id).to_bytes().to_vec(), v);
    OK
}

/// Hands the attribute stored under `id` to `f`, which copies it out and says whether it fit.
unsafe fn attr_get(this: *mut c_void, id: *const c_char, f: impl FnOnce(&Attr) -> bool) -> TResult {
    if id.is_null() {
        return INVALID_ARG;
    }
    match lock(&(*(this as *const Attributes)).map).get(CStr::from_ptr(id).to_bytes()) {
        Some(a) if f(a) => OK,
        _ => FALSE,
    }
}

unsafe extern "system" fn attr_set_int(this: *mut c_void, id: *const c_char, v: i64) -> TResult {
    attr_set(this, id, Attr::Int(v))
}

unsafe extern "system" fn attr_get_int(this: *mut c_void, id: *const c_char, out: *mut i64) -> TResult {
    attr_get(this, id, |a| match a {
        Attr::Int(v) if !out.is_null() => {
            unsafe { *out = *v };
            true
        }
        _ => false,
    })
}

unsafe extern "system" fn attr_set_float(this: *mut c_void, id: *const c_char, v: f64) -> TResult {
    attr_set(this, id, Attr::Float(v))
}

unsafe extern "system" fn attr_get_float(this: *mut c_void, id: *const c_char, out: *mut f64) -> TResult {
    attr_get(this, id, |a| match a {
        Attr::Float(v) if !out.is_null() => {
            unsafe { *out = *v };
            true
        }
        _ => false,
    })
}

unsafe extern "system" fn attr_set_string(this: *mut c_void, id: *const c_char, s: *const u16) -> TResult {
    if s.is_null() {
        return INVALID_ARG;
    }
    let mut n = 0;
    while *s.add(n) != 0 {
        n += 1;
    }
    attr_set(this, id, Attr::Str(std::slice::from_raw_parts(s, n).to_vec()))
}

unsafe extern "system" fn attr_get_string(this: *mut c_void, id: *const c_char, out: *mut u16, size_bytes: u32) -> TResult {
    attr_get(this, id, |a| match a {
        Attr::Str(s) if !out.is_null() && size_bytes >= 2 => {
            let n = s.len().min(size_bytes as usize / 2 - 1);
            unsafe {
                std::ptr::copy_nonoverlapping(s.as_ptr(), out, n);
                *out.add(n) = 0;
            }
            true
        }
        _ => false,
    })
}

unsafe extern "system" fn attr_set_binary(this: *mut c_void, id: *const c_char, data: *const c_void, size: u32) -> TResult {
    let bytes = if data.is_null() || size == 0 { Vec::new() } else { std::slice::from_raw_parts(data as *const u8, size as usize).to_vec() };
    attr_set(this, id, Attr::Bin(bytes))
}

/// The data stays owned by the list and valid until that attribute is replaced.
unsafe extern "system" fn attr_get_binary(this: *mut c_void, id: *const c_char, data: *mut *const c_void, size: *mut u32) -> TResult {
    attr_get(this, id, |a| match a {
        Attr::Bin(b) if !data.is_null() && !size.is_null() => {
            unsafe {
                *data = b.as_ptr() as *const c_void;
                *size = b.len() as u32;
            }
            true
        }
        _ => false,
    })
}

// ---- Edit handler ------------------------------------------------------------------------

/// What the plugin's edit handler shares with the host's UI and audio sides.
pub struct Shared {
    /// Parameter changes on their way to the processor (from the plugin's window or the host).
    pub to_audio: Mutex<rtrb::Producer<(u32, f64)>>,
    /// Held from dequeue through processing so a state snapshot sees each edit either
    /// in the processor's state or still in this queue.
    pub processing: Mutex<rtrb::Consumer<(u32, f64)>>,
    /// `restartComponent` flags not yet handled.
    pub restart: AtomicI32,
}

#[repr(C)]
struct Handler {
    vtbl: *const ComponentHandlerVtbl,
    refs: AtomicU32,
    shared: Arc<Shared>,
}

com_object!(Handler, handler_qi, handler_add_ref, handler_release, IID_COMPONENT_HANDLER);

static HANDLER_VTBL: ComponentHandlerVtbl = ComponentHandlerVtbl {
    query_interface: handler_qi,
    add_ref: handler_add_ref,
    release: handler_release,
    begin_edit: handler_mark,
    perform_edit: handler_perform,
    end_edit: handler_mark,
    restart_component: handler_restart,
};

pub fn new_handler(shared: Arc<Shared>) -> *mut c_void {
    Box::into_raw(Box::new(Handler { vtbl: &HANDLER_VTBL, refs: AtomicU32::new(1), shared })) as *mut c_void
}

unsafe extern "system" fn handler_mark(_this: *mut c_void, _id: u32) -> TResult {
    OK
}

unsafe extern "system" fn handler_perform(this: *mut c_void, id: u32, v: f64) -> TResult {
    let h = &*(this as *const Handler);
    let _ = lock(&h.shared.to_audio).push((id, v));
    OK
}

unsafe extern "system" fn handler_restart(this: *mut c_void, flags: i32) -> TResult {
    let h = &*(this as *const Handler);
    h.shared.restart.fetch_or(flags, Relaxed);
    OK
}

// ---- Editor frame ------------------------------------------------------------------------

#[repr(C)]
pub struct Frame {
    vtbl: *const PlugFrameVtbl,
    refs: AtomicU32,
    /// The editor window, or 0 while closed.
    pub hwnd: AtomicIsize,
    /// Set while the host resizes the window for the plugin, so the window's own resize
    /// notification isn't sent back to it.
    pub resizing: AtomicBool,
}

com_object!(Frame, frame_qi, frame_add_ref, frame_release, IID_PLUG_FRAME);

static FRAME_VTBL: PlugFrameVtbl = PlugFrameVtbl { query_interface: frame_qi, add_ref: frame_add_ref, release: frame_release, resize_view: frame_resize };

pub fn new_frame() -> *mut Frame {
    let f = Frame { vtbl: &FRAME_VTBL, refs: AtomicU32::new(1), hwnd: AtomicIsize::new(0), resizing: AtomicBool::new(false) };
    Box::into_raw(Box::new(f))
}

unsafe extern "system" fn frame_resize(this: *mut c_void, view: *mut c_void, r: *mut ViewRect) -> TResult {
    if view.is_null() || r.is_null() {
        return INVALID_ARG;
    }
    let f = &*(this as *const Frame);
    let mut rect = *r;
    let hwnd = f.hwnd.load(Relaxed);
    if hwnd != 0 {
        f.resizing.store(true, Relaxed);
        resize_for_plugin(hwnd, rect.width(), rect.height());
        f.resizing.store(false, Relaxed);
    }
    // Some plugins only update their layout from onSize, so the host always follows up with it.
    ((**(view as *const *const PlugViewVtbl)).on_size)(view, &mut rect);
    OK
}

// ---- Memory stream -----------------------------------------------------------------------

#[repr(C)]
struct Stream {
    vtbl: *const BStreamVtbl,
    refs: AtomicU32,
    buf: Mutex<(Vec<u8>, usize)>,
}

com_object!(Stream, stream_qi, stream_add_ref, stream_release, IID_BSTREAM);

static STREAM_VTBL: BStreamVtbl = BStreamVtbl {
    query_interface: stream_qi,
    add_ref: stream_add_ref,
    release: stream_release,
    read: stream_read,
    write: stream_write,
    seek: stream_seek,
    tell: stream_tell,
};

/// A growable in-memory `IBStream` for plugin state.
pub struct MemStream(*mut Stream);

impl MemStream {
    pub fn new(data: Vec<u8>) -> MemStream {
        let s = Stream { vtbl: &STREAM_VTBL, refs: AtomicU32::new(1), buf: Mutex::new((data, 0)) };
        MemStream(Box::into_raw(Box::new(s)))
    }
    pub fn ptr(&self) -> *mut c_void {
        self.0 as *mut c_void
    }
    pub fn rewind(&self) {
        unsafe { lock(&(*self.0).buf).1 = 0 };
    }
    pub fn take(&self) -> Vec<u8> {
        unsafe { std::mem::take(&mut lock(&(*self.0).buf).0) }
    }
}

impl Drop for MemStream {
    fn drop(&mut self) {
        unsafe { stream_release(self.0 as *mut c_void) };
    }
}

unsafe extern "system" fn stream_read(this: *mut c_void, buf: *mut c_void, n: i32, done: *mut i32) -> TResult {
    if buf.is_null() {
        return INVALID_ARG;
    }
    let mut g = lock(&(*(this as *const Stream)).buf);
    let (data, pos) = &mut *g;
    let k = (n.max(0) as usize).min(data.len().saturating_sub(*pos));
    std::ptr::copy_nonoverlapping(data.as_ptr().add(*pos), buf as *mut u8, k);
    *pos += k;
    if !done.is_null() {
        *done = k as i32;
    }
    OK
}

unsafe extern "system" fn stream_write(this: *mut c_void, buf: *mut c_void, n: i32, done: *mut i32) -> TResult {
    if buf.is_null() || n < 0 {
        return INVALID_ARG;
    }
    let mut g = lock(&(*(this as *const Stream)).buf);
    let (data, pos) = &mut *g;
    let n = n as usize;
    if data.len() < *pos + n {
        data.resize(*pos + n, 0);
    }
    std::ptr::copy_nonoverlapping(buf as *const u8, data.as_mut_ptr().add(*pos), n);
    *pos += n;
    if !done.is_null() {
        *done = n as i32;
    }
    OK
}

unsafe extern "system" fn stream_seek(this: *mut c_void, to: i64, mode: i32, result: *mut i64) -> TResult {
    let mut g = lock(&(*(this as *const Stream)).buf);
    let (data, pos) = &mut *g;
    let base = match mode {
        0 => 0,
        1 => *pos as i64,
        2 => data.len() as i64,
        _ => return INVALID_ARG,
    };
    *pos = (base + to).max(0) as usize;
    if !result.is_null() {
        *result = *pos as i64;
    }
    OK
}

unsafe extern "system" fn stream_tell(this: *mut c_void, out: *mut i64) -> TResult {
    if out.is_null() {
        return INVALID_ARG;
    }
    *out = lock(&(*(this as *const Stream)).buf).1 as i64;
    OK
}

// ---- Real-time parameter and event lists (allocated once, reused every block) --------------

const MAX_POINTS: usize = 16;

#[repr(C)]
pub struct ParamQueue {
    vtbl: *const ParamValueQueueVtbl,
    id: u32,
    count: i32,
    points: [(i32, f64); MAX_POINTS],
}

impl ParamQueue {
    fn push(&mut self, offset: i32, value: f64) -> i32 {
        let n = self.count as usize;
        if n > 0 && self.points[n - 1].0 >= offset {
            // Same moment (or out of order): the newer value wins and the order holds.
            self.points[n - 1].1 = value;
            return n as i32 - 1;
        }
        if n < MAX_POINTS {
            self.points[n] = (offset, value);
            self.count += 1;
            return n as i32;
        }
        self.points[n - 1] = (offset, value);
        n as i32 - 1
    }
}

#[repr(C)]
pub struct ParamChanges {
    vtbl: *const ParameterChangesVtbl,
    count: i32,
    queues: Box<[ParamQueue]>,
}

static CHANGES_VTBL: ParameterChangesVtbl = ParameterChangesVtbl {
    query_interface: changes_qi,
    add_ref: no_ref,
    release: no_ref,
    get_parameter_count: changes_count,
    get_parameter_data: changes_data,
    add_parameter_data: changes_add,
};

static QUEUE_VTBL: ParamValueQueueVtbl = ParamValueQueueVtbl {
    query_interface: queue_qi,
    add_ref: no_ref,
    release: no_ref,
    get_parameter_id: queue_id,
    get_point_count: queue_count,
    get_point: queue_point,
    add_point: queue_add,
};

impl ParamChanges {
    pub fn new(cap: usize) -> Box<ParamChanges> {
        let queues = (0..cap).map(|_| ParamQueue { vtbl: &QUEUE_VTBL, id: 0, count: 0, points: [(0, 0.0); MAX_POINTS] }).collect();
        Box::new(ParamChanges { vtbl: &CHANGES_VTBL, count: 0, queues })
    }
    pub fn ptr(&mut self) -> *mut c_void {
        self as *mut ParamChanges as *mut c_void
    }
    pub fn clear(&mut self) {
        self.count = 0;
    }
    fn queue(&mut self, id: u32) -> Option<(usize, &mut ParamQueue)> {
        let n = self.count as usize;
        if let Some(i) = self.queues[..n].iter().position(|q| q.id == id) {
            return Some((i, &mut self.queues[i]));
        }
        if n == self.queues.len() {
            return None;
        }
        self.count += 1;
        let q = &mut self.queues[n];
        q.id = id;
        q.count = 0;
        Some((n, q))
    }
    /// Points for one parameter must arrive in time order.
    pub fn add(&mut self, id: u32, offset: i32, value: f64) {
        if let Some((_, q)) = self.queue(id) {
            q.push(offset, value);
        }
    }
    /// The final value of every parameter that changed.
    pub fn last_values(&self) -> impl Iterator<Item = (u32, f64)> + '_ {
        self.queues[..self.count as usize].iter().filter(|q| q.count > 0).map(|q| (q.id, q.points[q.count as usize - 1].1))
    }
}

unsafe extern "system" fn changes_qi(this: *mut c_void, iid: *const Tuid, obj: *mut *mut c_void) -> TResult {
    self_qi(this, iid, obj, &IID_PARAMETER_CHANGES)
}

unsafe extern "system" fn changes_count(this: *mut c_void) -> i32 {
    (*(this as *const ParamChanges)).count
}

unsafe extern "system" fn changes_data(this: *mut c_void, index: i32) -> *mut c_void {
    let c = &mut *(this as *mut ParamChanges);
    if index < 0 || index >= c.count {
        return null_mut();
    }
    &mut c.queues[index as usize] as *mut ParamQueue as *mut c_void
}

unsafe extern "system" fn changes_add(this: *mut c_void, id: *const u32, index: *mut i32) -> *mut c_void {
    if id.is_null() {
        return null_mut();
    }
    match (*(this as *mut ParamChanges)).queue(*id) {
        Some((i, q)) => {
            if !index.is_null() {
                *index = i as i32;
            }
            q as *mut ParamQueue as *mut c_void
        }
        None => null_mut(),
    }
}

unsafe extern "system" fn queue_qi(this: *mut c_void, iid: *const Tuid, obj: *mut *mut c_void) -> TResult {
    self_qi(this, iid, obj, &IID_PARAM_VALUE_QUEUE)
}

unsafe extern "system" fn queue_id(this: *mut c_void) -> u32 {
    (*(this as *const ParamQueue)).id
}

unsafe extern "system" fn queue_count(this: *mut c_void) -> i32 {
    (*(this as *const ParamQueue)).count
}

unsafe extern "system" fn queue_point(this: *mut c_void, i: i32, offset: *mut i32, value: *mut f64) -> TResult {
    let q = &*(this as *const ParamQueue);
    if i < 0 || i >= q.count {
        return INVALID_ARG;
    }
    let (o, v) = q.points[i as usize];
    if !offset.is_null() {
        *offset = o;
    }
    if !value.is_null() {
        *value = v;
    }
    OK
}

unsafe extern "system" fn queue_add(this: *mut c_void, offset: i32, value: f64, index: *mut i32) -> TResult {
    let i = (*(this as *mut ParamQueue)).push(offset, value);
    if !index.is_null() {
        *index = i;
    }
    OK
}

#[repr(C)]
pub struct EventList {
    vtbl: *const EventListVtbl,
    events: Vec<Event>,
}

static EVENTS_VTBL: EventListVtbl = EventListVtbl {
    query_interface: events_qi,
    add_ref: no_ref,
    release: no_ref,
    get_event_count: events_count,
    get_event: events_get,
    add_event: events_add,
};

impl EventList {
    pub fn new(cap: usize) -> Box<EventList> {
        Box::new(EventList { vtbl: &EVENTS_VTBL, events: Vec::with_capacity(cap) })
    }
    pub fn ptr(&mut self) -> *mut c_void {
        self as *mut EventList as *mut c_void
    }
    pub fn clear(&mut self) {
        self.events.clear();
    }
    pub fn events(&self) -> &[Event] {
        &self.events
    }
    /// Never allocates: events past the capacity are dropped.
    pub fn push(&mut self, e: Event) {
        if self.events.len() < self.events.capacity() {
            self.events.push(e);
        }
    }
}

unsafe extern "system" fn events_qi(this: *mut c_void, iid: *const Tuid, obj: *mut *mut c_void) -> TResult {
    self_qi(this, iid, obj, &IID_EVENT_LIST)
}

unsafe extern "system" fn events_count(this: *mut c_void) -> i32 {
    (*(this as *const EventList)).events.len() as i32
}

unsafe extern "system" fn events_get(this: *mut c_void, i: i32, out: *mut Event) -> TResult {
    let l = &*(this as *const EventList);
    match usize::try_from(i).ok().and_then(|i| l.events.get(i)) {
        Some(e) if !out.is_null() => {
            *out = *e;
            OK
        }
        _ => INVALID_ARG,
    }
}

unsafe extern "system" fn events_add(this: *mut c_void, e: *mut Event) -> TResult {
    if e.is_null() {
        return INVALID_ARG;
    }
    let l = &mut *(this as *mut EventList);
    if l.events.len() < l.events.capacity() {
        l.events.push(*e);
        OK
    } else {
        FALSE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_stream_reads_writes_seeks_and_grows() {
        let s = MemStream::new(vec![1, 2, 3, 4]);
        let p = s.ptr();
        let mut buf = [0u8; 8];
        let mut done = 0i32;
        let mut pos = 0i64;
        unsafe {
            let vt = &**(p as *const *const BStreamVtbl);
            assert_eq!((vt.read)(p, buf.as_mut_ptr() as *mut c_void, 2, &mut done), OK);
            assert_eq!((done, &buf[..2]), (2, &[1, 2][..]));
            assert_eq!((vt.read)(p, buf.as_mut_ptr() as *mut c_void, 8, &mut done), OK);
            assert_eq!((done, &buf[..2]), (2, &[3, 4][..]));
            assert_eq!((vt.tell)(p, &mut pos), OK);
            assert_eq!(pos, 4);
            assert_eq!((vt.seek)(p, 1, 0, &mut pos), OK);
            assert_eq!(pos, 1);
            assert_eq!((vt.seek)(p, 2, 1, &mut pos), OK);
            assert_eq!(pos, 3);
            assert_eq!((vt.seek)(p, -10, 1, &mut pos), OK);
            assert_eq!(pos, 0);
            assert_eq!((vt.seek)(p, -1, 2, &mut pos), OK);
            assert_eq!(pos, 3);
            assert_eq!((vt.seek)(p, 0, 7, &mut pos), INVALID_ARG);
            let data = [9u8, 8, 7];
            assert_eq!((vt.write)(p, data.as_ptr() as *mut c_void, 3, &mut done), OK);
            assert_eq!(done, 3);
            assert_eq!((vt.read)(p, std::ptr::null_mut(), 1, &mut done), INVALID_ARG);
            assert_eq!((vt.write)(p, std::ptr::null_mut(), 1, &mut done), INVALID_ARG);
            assert_eq!((vt.write)(p, buf.as_mut_ptr() as *mut c_void, -1, &mut done), INVALID_ARG);
            assert_eq!((vt.tell)(p, std::ptr::null_mut()), INVALID_ARG);
            assert_eq!((vt.seek)(p, 0, 0, std::ptr::null_mut()), OK);
        }
        assert_eq!(s.take(), vec![1, 2, 3, 9, 8, 7]);
    }

    #[test]
    fn host_creates_message_and_attribute_objects_that_answer_com_calls() {
        let host = host_context();
        let host_vt = unsafe { &**(host as *const *const HostApplicationVtbl) };
        let mut name = [0u16; 64];
        unsafe { assert_eq!((host_vt.get_name)(host, name.as_mut_ptr()), OK) };
        assert_eq!(wstr(&name), "Pedalboard Host");

        let mut msg = null_mut();
        let iid = IID_MESSAGE;
        unsafe { assert_eq!((host_vt.create_instance)(host, &iid, &IID_MESSAGE, &mut msg), OK) };
        assert!(!msg.is_null());
        let msg_vt = unsafe { &**(msg as *const *const MessageVtbl) };
        unsafe {
            // The message handles its id and owns an attribute list.
            let id = CString::new("hello").unwrap();
            (msg_vt.set_message_id)(msg, id.as_ptr());
            assert_eq!(CStr::from_ptr((msg_vt.get_message_id)(msg)), CStr::from_ptr(id.as_ptr()));
            (msg_vt.set_message_id)(msg, std::ptr::null());
            assert!((msg_vt.get_message_id)(msg).is_null());
            let attrs = (msg_vt.get_attributes)(msg);
            assert!(!attrs.is_null());
            let av = &**(attrs as *const *const AttributeListVtbl);

            let ki = CString::new("k_i").unwrap();
            let mut i = 0i64;
            assert_eq!((av.set_int)(attrs, ki.as_ptr(), -42), OK);
            assert_eq!((av.get_int)(attrs, ki.as_ptr(), &mut i), OK);
            assert_eq!(i, -42);
            assert_eq!((av.get_int)(attrs, ki.as_ptr(), std::ptr::null_mut()), FALSE);
            let mut f = 0f64;
            assert_eq!((av.get_float)(attrs, ki.as_ptr(), &mut f), FALSE);
            assert_eq!((av.set_int)(attrs, std::ptr::null(), 1), INVALID_ARG);
            assert_eq!((av.get_int)(attrs, std::ptr::null(), &mut i), INVALID_ARG);

            let kf = CString::new("k_f").unwrap();
            assert_eq!((av.set_float)(attrs, kf.as_ptr(), 1.25), OK);
            assert_eq!((av.get_float)(attrs, kf.as_ptr(), &mut f), OK);
            assert_eq!(f, 1.25);
            let missing = CString::new("missing").unwrap();
            assert_eq!((av.get_float)(attrs, missing.as_ptr(), &mut f), FALSE);

            let ks = CString::new("k_s").unwrap();
            let src: Vec<u16> = "Hello\0".encode_utf16().collect();
            assert_eq!((av.set_string)(attrs, ks.as_ptr(), src.as_ptr()), OK);
            let mut small = [0xFFFFu16; 4];
            assert_eq!((av.get_string)(attrs, ks.as_ptr(), small.as_mut_ptr(), (small.len() * 2) as u32), OK);
            assert_eq!(wstr(&small), "Hel");
            let mut full = [0u16; 16];
            assert_eq!((av.get_string)(attrs, ks.as_ptr(), full.as_mut_ptr(), (full.len() * 2) as u32), OK);
            assert_eq!(wstr(&full), "Hello");
            assert_eq!((av.set_string)(attrs, ks.as_ptr(), std::ptr::null()), INVALID_ARG);

            let kb = CString::new("k_b").unwrap();
            let bytes = [1u8, 2, 3, 4];
            assert_eq!((av.set_binary)(attrs, kb.as_ptr(), bytes.as_ptr() as *const c_void, bytes.len() as u32), OK);
            let mut out_ptr: *const c_void = std::ptr::null();
            let mut out_len = 0u32;
            assert_eq!((av.get_binary)(attrs, kb.as_ptr(), &mut out_ptr, &mut out_len), OK);
            assert_eq!(out_len as usize, 4);
            let got = std::slice::from_raw_parts(out_ptr as *const u8, out_len as usize);
            assert_eq!(got, &bytes[..]);
            // An empty binary is allowed even with a null source pointer.
            let ke = CString::new("k_e").unwrap();
            assert_eq!((av.set_binary)(attrs, ke.as_ptr(), std::ptr::null(), 0), OK);
            assert_eq!((av.get_binary)(attrs, ke.as_ptr(), &mut out_ptr, &mut out_len), OK);
            assert_eq!(out_len, 0);

            // Querying an unknown interface or a null id fails cleanly.
            let mut out = msg;
            assert_eq!((host_vt.query_interface)(host, &IID_COMPONENT, &mut out), NO_INTERFACE);
            assert!(out.is_null());
            let mut null_out = msg;
            assert_eq!((host_vt.query_interface)(host, std::ptr::null(), &mut null_out), NO_INTERFACE);
            assert!(null_out.is_null());
            assert_eq!((av.get_string)(attrs, ks.as_ptr(), full.as_mut_ptr(), 1), FALSE);
            assert_eq!((av.get_string)(attrs, ks.as_ptr(), std::ptr::null_mut(), 16), FALSE);
            assert_eq!((av.get_binary)(attrs, kb.as_ptr(), std::ptr::null_mut(), &mut out_len), FALSE);
            assert_eq!((av.get_binary)(attrs, missing.as_ptr(), &mut out_ptr, &mut out_len), FALSE);
            assert_eq!((msg_vt.release)(msg), 0);

            let list_iid = IID_ATTRIBUTE_LIST;
            let mut list = null_mut();
            assert_eq!((host_vt.create_instance)(host, &list_iid, &list_iid, &mut list), OK);
            assert!(!list.is_null());
            let lv = &**(list as *const *const AttributeListVtbl);
            assert_eq!((lv.release)(list), 0);
        }
    }

    #[test]
    fn component_handler_forwards_edits_and_restart_flags() {
        let (to_audio, processing) = rtrb::RingBuffer::<(u32, f64)>::new(4);
        let shared = Arc::new(Shared { to_audio: Mutex::new(to_audio), processing: Mutex::new(processing), restart: AtomicI32::new(0) });
        let h = new_handler(shared.clone());
        unsafe {
            let vt = &**(h as *const *const ComponentHandlerVtbl);
            assert_eq!((vt.begin_edit)(h, 1), OK);
            assert_eq!((vt.perform_edit)(h, 7, 0.5), OK);
            assert_eq!((vt.restart_component)(h, RESTART_LATENCY | RESTART_PARAM_TITLES), OK);
            assert_eq!((vt.end_edit)(h, 1), OK);
        }
        assert_eq!(shared.restart.load(Relaxed), RESTART_LATENCY | RESTART_PARAM_TITLES);
        assert_eq!(shared.processing.lock().unwrap().pop().ok(), Some((7, 0.5)));
        unsafe { release(h) };
    }

    #[test]
    fn parameter_changes_merge_points_keep_latest_values_and_are_bounded() {
        let mut c = ParamChanges::new(2);
        c.add(10, 0, 0.25);
        c.add(10, 16, 0.75);
        c.add(20, 0, 0.5);
        c.add(20, 0, 0.6);
        c.add(30, 0, 1.0); // no third queue exists
        assert_eq!(c.last_values().collect::<Vec<_>>(), vec![(10, 0.75), (20, 0.6)]);
        let p = c.ptr();
        unsafe {
            let vt = &**(p as *const *const ParameterChangesVtbl);
            assert_eq!((vt.get_parameter_count)(p), 2);
            assert!((vt.get_parameter_data)(p, 5).is_null());
            let q = (vt.get_parameter_data)(p, 0) as *mut ParamQueue;
            assert!(!q.is_null());
            let qv = q as *mut c_void;
            let qvt = &**(q as *const *const ParamValueQueueVtbl);
            assert_eq!((qvt.get_parameter_id)(qv), 10);
            assert_eq!((qvt.get_point_count)(qv), 2);
            let (mut off, mut val) = (0, 0.0);
            assert_eq!((qvt.get_point)(qv, 1, &mut off, &mut val), OK);
            assert_eq!((off, val), (16, 0.75));
            assert_eq!((qvt.get_point)(qv, 2, &mut off, &mut val), INVALID_ARG);
            let mut idx = -1;
            // An earlier or same-time point replaces the latest point.
            assert_eq!((qvt.add_point)(qv, 10, 0.1, &mut idx), OK);
            assert_eq!((idx, (qvt.get_point_count)(qv)), (1, 2));
            for i in 0..20 {
                assert_eq!((qvt.add_point)(qv, 100 + i, i as f64, &mut idx), OK);
            }
            assert_eq!((qvt.get_point_count)(qv), MAX_POINTS as i32);
            assert_eq!(idx, MAX_POINTS as i32 - 1);
            assert_eq!((qvt.get_point)(qv, MAX_POINTS as i32 - 1, &mut off, &mut val), OK);
            assert_eq!((off, val), (119, 19.0));
            let mut id = 20u32;
            let mut index: i32 = -1;
            let q20 = (vt.add_parameter_data)(p, &id, &mut index) as *mut ParamQueue;
            assert!(!q20.is_null());
            assert_eq!(index, 1);
            let q20v = q20 as *mut c_void;
            let q20vt = &**(q20 as *const *const ParamValueQueueVtbl);
            assert_eq!((q20vt.get_parameter_id)(q20v), 20);
            id = 40;
            assert!((vt.add_parameter_data)(p, &id, &mut index).is_null());
            assert!((vt.add_parameter_data)(p, std::ptr::null(), &mut index).is_null());
        }
    }

    #[test]
    fn event_list_caps_its_preallocated_storage_and_clears() {
        fn ev(kind: u16) -> Event {
            Event { bus_index: 0, sample_offset: 0, ppq_position: 0.0, flags: 0, kind, body: EventBody { raw: [0; 3] } }
        }
        let mut l = EventList::new(2);
        let cap = l.events.capacity();
        assert!(cap >= 2);
        for i in 1..=cap as u16 {
            l.push(ev(i));
        }
        l.push(ev(999));
        assert_eq!(l.events().len(), cap);
        assert_eq!(l.events().last().unwrap().kind, cap as u16);
        let p = l.ptr();
        unsafe {
            let vt = &**(p as *const *const EventListVtbl);
            assert_eq!((vt.get_event_count)(p), cap as i32);
            let mut out = ev(0);
            assert_eq!((vt.get_event)(p, 1, &mut out), OK);
            assert_eq!(out.kind, 2);
            assert_eq!((vt.get_event)(p, -1, &mut out), INVALID_ARG);
            assert_eq!((vt.get_event)(p, cap as i32, &mut out), INVALID_ARG);
            assert_eq!((vt.add_event)(p, std::ptr::null_mut()), INVALID_ARG);
            let mut e = ev(4);
            assert_eq!((vt.add_event)(p, &mut e), FALSE);
            l.clear();
            assert_eq!((vt.add_event)(p, &mut e), OK);
            assert_eq!((vt.get_event_count)(p), 1);
            assert_eq!(l.events()[0].kind, 4);
        }
    }

    #[test]
    fn memory_stream_rewind_resets_the_cursor_and_take_empties_the_buffer() {
        let s = MemStream::new(vec![5, 6, 7]);
        let p = s.ptr();
        let mut buf = [0u8; 2];
        let mut done = 0i32;
        unsafe {
            let vt = &**(p as *const *const BStreamVtbl);
            assert_eq!((vt.read)(p, buf.as_mut_ptr() as *mut c_void, 2, &mut done), OK);
            assert_eq!((done, buf), (2, [5, 6]));
        }
        s.rewind();
        unsafe {
            let vt = &**(p as *const *const BStreamVtbl);
            assert_eq!((vt.read)(p, buf.as_mut_ptr() as *mut c_void, 2, &mut done), OK);
            assert_eq!((done, buf), (2, [5, 6]));
        }
        assert_eq!(s.take(), vec![5, 6, 7]);
        assert!(s.take().is_empty());
    }

    #[test]
    fn memory_stream_drop_releases_its_com_reference() {
        let s = MemStream::new(Vec::new());
        let p = s.ptr();
        unsafe {
            let vt = &**(p as *const *const BStreamVtbl);
            assert_eq!((vt.add_ref)(p), 2);
            drop(s);
            // The extra reference keeps the stream alive while checking the drop released one.
            assert_eq!((vt.add_ref)(p), 2);
            assert_eq!((vt.release)(p), 1);
            assert_eq!((vt.release)(p), 0);
        }
    }

    #[test]
    fn message_drop_releases_its_attribute_list() {
        let msg = new_message();
        unsafe {
            let mvt = &**(msg as *const *const MessageVtbl);
            let attrs = (mvt.get_attributes)(msg);
            let avt = &**(attrs as *const *const AttributeListVtbl);
            assert_eq!((avt.add_ref)(attrs), 2);
            assert_eq!((mvt.release)(msg), 0);
            assert_eq!((avt.add_ref)(attrs), 2);
            assert_eq!((avt.release)(attrs), 1);
            assert_eq!((avt.release)(attrs), 0);
        }
    }

    #[test]
    fn new_frame_creates_a_plug_frame_object() {
        let f = new_frame();
        assert!(!f.is_null());
        unsafe {
            let raw = f as *mut c_void;
            let vt = &**(raw as *const *const PlugFrameVtbl);
            let mut out = null_mut();
            assert_eq!((vt.query_interface)(raw, &IID_PLUG_FRAME, &mut out), OK);
            assert_eq!(out, raw);
            assert_eq!((vt.release)(out), 1);
            let mut rect = ViewRect { left: 0, top: 0, right: 10, bottom: 20 };
            assert_eq!((vt.resize_view)(raw, null_mut(), &mut rect), INVALID_ARG);
            assert_eq!((vt.resize_view)(raw, raw, null_mut()), INVALID_ARG);
            let mut wrong = raw;
            assert_eq!((vt.query_interface)(raw, &IID_BSTREAM, &mut wrong), NO_INTERFACE);
            assert!(wrong.is_null());
            assert_eq!((vt.release)(raw), 0);
        }
    }

    #[test]
    fn parameter_queue_merges_same_or_earlier_points_and_caps_at_max_points() {
        let mut q = ParamQueue { vtbl: &QUEUE_VTBL, id: 7, count: 0, points: [(0, 0.0); MAX_POINTS] };
        assert_eq!(q.push(5, 0.1), 0);
        assert_eq!(q.push(5, 0.2), 0);
        assert_eq!(q.push(4, 0.3), 0);
        assert_eq!((q.count, q.points[0]), (1, (5, 0.3)));
        assert_eq!(q.push(6, 0.4), 1);
        assert_eq!((q.count, q.points[1]), (2, (6, 0.4)));
        for i in 0..20 {
            q.push(10 + i, i as f64);
        }
        assert_eq!(q.count as usize, MAX_POINTS);
        assert_eq!(q.points[MAX_POINTS - 1], (29, 19.0));
    }

    #[test]
    fn parameter_changes_clear_drops_all_queues_and_skips_unused_ones() {
        let mut c = ParamChanges::new(2);
        c.add(1, 0, 0.25);
        let p = c.ptr();
        unsafe {
            let vt = &**(p as *const *const ParameterChangesVtbl);
            let mut id = 2u32;
            let mut index = -1;
            assert!(!(vt.add_parameter_data)(p, &id, &mut index).is_null());
            assert_eq!(index, 1);
            assert_eq!((vt.get_parameter_count)(p), 2);
            // A queue with no points contributes nothing to the block's final values.
            assert_eq!(c.last_values().collect::<Vec<_>>(), vec![(1, 0.25)]);
            c.clear();
            assert_eq!((vt.get_parameter_count)(p), 0);
            assert!(c.last_values().next().is_none());
            assert!((vt.get_parameter_data)(p, 0).is_null());
            id = 5;
            index = -1;
            assert!(!(vt.add_parameter_data)(p, &id, &mut index).is_null());
            assert_eq!(index, 0);
            assert!(c.last_values().next().is_none());
        }
        c.add(5, 0, 0.75);
        assert_eq!(c.last_values().collect::<Vec<_>>(), vec![(5, 0.75)]);
    }
}
