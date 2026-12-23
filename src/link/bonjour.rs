//! Finds receivers through the system's Bonjour. iOS doesn't let apps broadcast without a
//! special entitlement, but browsing for a service declared in Info.plist is fine.

use super::discovery::Found;
use crate::store::clean_name;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::net::ToSocketAddrs;
use std::time::{Duration, Instant};

type Ref = *mut c_void;
type BrowseReply = extern "C" fn(Ref, u32, u32, i32, *const c_char, *const c_char, *const c_char, *mut c_void);
type ResolveReply = extern "C" fn(Ref, u32, u32, i32, *const c_char, *const c_char, u16, u16, *const u8, *mut c_void);

unsafe extern "C" {
    fn DNSServiceBrowse(r: *mut Ref, flags: u32, iface: u32, kind: *const c_char, domain: *const c_char, cb: BrowseReply, ctx: *mut c_void) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn DNSServiceResolve(
        r: *mut Ref,
        flags: u32,
        iface: u32,
        name: *const c_char,
        kind: *const c_char,
        domain: *const c_char,
        cb: ResolveReply,
        ctx: *mut c_void,
    ) -> i32;
    fn DNSServiceRefSockFD(r: Ref) -> c_int;
    fn DNSServiceProcessResult(r: Ref) -> i32;
    fn DNSServiceRefDeallocate(r: Ref);
}

struct Query(Ref);

impl Drop for Query {
    fn drop(&mut self) {
        // SAFETY: the ref came from a successful DNSService call and is freed once.
        unsafe { DNSServiceRefDeallocate(self.0) }
    }
}

impl Query {
    /// Runs callbacks on this thread until `done` or the time is up.
    fn pump(&self, limit: Duration, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + limit;
        while !done() {
            let left = end.saturating_duration_since(Instant::now()).as_millis() as c_int;
            if left == 0 {
                return;
            }
            // SAFETY: the ref is alive, and `poll` gets one valid entry.
            unsafe {
                let mut fd = libc::pollfd { fd: DNSServiceRefSockFD(self.0), events: libc::POLLIN, revents: 0 };
                if libc::poll(&mut fd, 1, left) <= 0 || DNSServiceProcessResult(self.0) != 0 {
                    return;
                }
            }
        }
    }
}

struct Service {
    iface: u32,
    name: CString,
    kind: CString,
    domain: CString,
}

extern "C" fn on_browse(_: Ref, flags: u32, iface: u32, err: i32, name: *const c_char, kind: *const c_char, domain: *const c_char, ctx: *mut c_void) {
    const ADD: u32 = 2;
    if err != 0 || flags & ADD == 0 {
        return;
    }
    // SAFETY: strings are valid for the callback, and ctx is the Vec passed to DNSServiceBrowse.
    unsafe {
        let own = |p| CStr::from_ptr(p).to_owned();
        (*ctx.cast::<Vec<Service>>()).push(Service { iface, name: own(name), kind: own(kind), domain: own(domain) });
    }
}

struct Resolved {
    host: String,
    port: u16,
    id: Option<[u8; 8]>,
}

extern "C" fn on_resolve(_: Ref, _: u32, _: u32, err: i32, _: *const c_char, host: *const c_char, port: u16, txt_len: u16, txt: *const u8, ctx: *mut c_void) {
    if err != 0 {
        return;
    }
    // SAFETY: as above; `txt` holds `txt_len` bytes.
    unsafe {
        let txt = if txt_len == 0 { &[][..] } else { std::slice::from_raw_parts(txt, txt_len as usize) };
        *ctx.cast::<Option<Resolved>>() =
            Some(Resolved { host: CStr::from_ptr(host).to_string_lossy().into_owned(), port: u16::from_be(port), id: id_from_txt(txt) });
    }
}

/// TXT records are length-prefixed strings; ours has `id=<16 hex digits>`.
fn id_from_txt(mut txt: &[u8]) -> Option<[u8; 8]> {
    while let Some((len, rest)) = txt.split_first() {
        let (entry, next) = rest.split_at_checked(*len as usize)?;
        if let Some(hex) = entry.strip_prefix(b"id=") {
            return u64::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok().map(u64::to_be_bytes);
        }
        txt = next;
    }
    None
}

pub fn browse(limit: Duration) -> Vec<Found> {
    let mut services: Vec<Service> = vec![];
    let mut raw = std::ptr::null_mut();
    // SAFETY: `services` outlives the query, which only calls back from `pump` below.
    let err = unsafe { DNSServiceBrowse(&mut raw, 0, 0, c"_voxlan._udp".as_ptr(), std::ptr::null(), on_browse, (&raw mut services).cast()) };
    if err != 0 {
        return vec![];
    }
    Query(raw).pump(limit, || false);

    let mut found: Vec<Found> = vec![];
    for s in services {
        let mut answer: Option<Resolved> = None;
        let mut raw = std::ptr::null_mut();
        // SAFETY: as above, with `answer` as the context.
        let err = unsafe { DNSServiceResolve(&mut raw, 0, s.iface, s.name.as_ptr(), s.kind.as_ptr(), s.domain.as_ptr(), on_resolve, (&raw mut answer).cast()) };
        if err != 0 {
            continue;
        }
        let seen = &raw const answer;
        // SAFETY: `answer` is only written inside `pump` on this same thread.
        Query(raw).pump(Duration::from_secs(1), || unsafe { (*seen).is_some() });
        let Some(Resolved { host, port, id: Some(id) }) = answer else { continue };
        let addrs: Vec<_> = (host.as_str(), port).to_socket_addrs().map(Iterator::collect).unwrap_or_default();
        match found.iter_mut().find(|f| f.id == id) {
            Some(f) => f.addrs.extend(addrs.into_iter().filter(|a| !f.addrs.contains(a)).collect::<Vec<_>>()),
            None if addrs.is_empty() => {}
            None => found.push(Found { id, name: clean_name(&s.name.to_string_lossy()), addrs }),
        }
    }
    found
}
