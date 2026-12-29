//! H.264 through FFmpeg's libavcodec, which most Linux desktops have for their video player.
//! It's looked up while running, so voxlan starts without it as well and gets JPEGs then.

pub use super::nv12::Decoded;
use rune::native_surface::Matrix;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;
use std::sync::LazyLock;

/// What `AVCodec` and `AVCodecContext` have in them changes, so only FFmpeg looks inside.
type Opaque = *mut c_void;

/// The beginning of `AVPacket`, the same in all the versions below.
#[repr(C)]
struct Packet {
    _buf: Opaque,
    _pts: i64,
    _dts: i64,
    data: *mut u8,
    size: c_int,
}

/// The beginning of `AVFrame`, likewise.
#[repr(C)]
struct Frame {
    data: [*const u8; 8],
    stride: [c_int; 8],
    _extended: Opaque,
    width: c_int,
    height: c_int,
    _samples: c_int,
    format: c_int,
}

/// FFmpeg 4 to 8.
const NAMES: [&CStr; 5] = [c"libavcodec.so.62", c"libavcodec.so.61", c"libavcodec.so.60", c"libavcodec.so.59", c"libavcodec.so.58"];
/// `AV_PIX_FMT_YUV420P`, and the same with the full range.
const YUV420: [c_int; 2] = [0, 12];

macro_rules! library {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        struct Lib {
            $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }

        impl Lib {
            unsafe fn load() -> Option<Lib> {
                // SAFETY: these are the documented signatures, and the library stays loaded.
                unsafe {
                    let lib = NAMES.iter().map(|n| libc::dlopen(n.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL)).find(|l| !l.is_null())?;
                    Some(Lib {
                        // Also finds what's in libavutil, as libavcodec brings that along.
                        $($name: {
                            let found = libc::dlsym(lib, concat!(stringify!($name), "\0").as_ptr().cast());
                            if found.is_null() {
                                return None;
                            }
                            std::mem::transmute::<Opaque, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(found)
                        },)*
                    })
                }
            }
        }
    };
}

library! {
    avcodec_find_decoder_by_name: fn(*const c_char) -> Opaque;
    avcodec_alloc_context3: fn(Opaque) -> Opaque;
    avcodec_open2: fn(Opaque, Opaque, Opaque) -> c_int;
    avcodec_send_packet: fn(Opaque, *const Packet) -> c_int;
    avcodec_receive_frame: fn(Opaque, *mut Frame) -> c_int;
    avcodec_free_context: fn(*mut Opaque);
    av_packet_alloc: fn() -> *mut Packet;
    av_new_packet: fn(*mut Packet, c_int) -> c_int;
    av_packet_unref: fn(*mut Packet);
    av_packet_free: fn(*mut *mut Packet);
    av_frame_alloc: fn() -> *mut Frame;
    av_frame_free: fn(*mut *mut Frame);
    av_opt_set: fn(Opaque, *const c_char, *const c_char, c_int) -> c_int;
    av_opt_get_int: fn(Opaque, *const c_char, c_int, *mut i64) -> c_int;
    av_log_set_level: fn(c_int);
}

static LIB: LazyLock<Option<Lib>> = LazyLock::new(|| {
    // SAFETY: loading it has no conditions.
    let lib = unsafe { Lib::load() }?;
    // It has a lot to say about pictures that got lost on the way.
    unsafe { (lib.av_log_set_level)(-8) };
    Some(lib)
});

/// Belongs to the thread that made it.
pub struct Decoder {
    lib: &'static Lib,
    context: Opaque,
    packet: *mut Packet,
    frame: *mut Frame,
}

impl Decoder {
    pub fn new() -> Option<Decoder> {
        let lib = LIB.as_ref()?;
        // FFmpeg's own, or the one Fedora has in its place. Others only work with some graphics cards.
        [c"h264", c"libopenh264"].iter().find_map(|name| {
            // SAFETY: everything it hands out is checked, and `Drop` frees what there is.
            unsafe {
                let codec = (lib.avcodec_find_decoder_by_name)(name.as_ptr());
                if codec.is_null() {
                    return None;
                }
                let d = Decoder { lib, context: (lib.avcodec_alloc_context3)(codec), packet: (lib.av_packet_alloc)(), frame: (lib.av_frame_alloc)() };
                if d.context.is_null() || d.packet.is_null() || d.frame.is_null() {
                    return None;
                }
                // More threads would each hold on to a picture.
                for (key, value) in [(c"threads", c"1"), (c"flags", c"+low_delay")] {
                    (lib.av_opt_set)(d.context, key.as_ptr(), value.as_ptr(), 0);
                }
                ((lib.avcodec_open2)(d.context, codec, ptr::null_mut()) == 0).then_some(d)
            }
        })
    }

    /// `None` if it wants to see more before it shows anything.
    pub fn decode(&mut self, picture: &[u8]) -> Result<Option<Decoded>, String> {
        let size = c_int::try_from(picture.len()).map_err(|e| e.to_string())?;
        let check = |said: c_int| if said < 0 { Err(format!("libavcodec: {said}")) } else { Ok(()) };
        // SAFETY: the packet gets as much room as it's asked for, and some more that FFmpeg needs.
        unsafe {
            check((self.lib.av_new_packet)(self.packet, size))?;
            ptr::copy_nonoverlapping(picture.as_ptr(), (*self.packet).data, picture.len());
            debug_assert_eq!((*self.packet).size, size);
            let sent = (self.lib.avcodec_send_packet)(self.context, self.packet);
            (self.lib.av_packet_unref)(self.packet);
            check(sent)?;
            let mut newest = None;
            loop {
                match (self.lib.avcodec_receive_frame)(self.context, self.frame) {
                    0 => newest = Some(self.copy()?),
                    e if e == -libc::EAGAIN => return Ok(newest),
                    e => check(e)?,
                }
            }
        }
    }

    /// The picture that just came out.
    unsafe fn copy(&self) -> Result<Decoded, String> {
        // SAFETY: a frame that was received has these three planes, with as many rows of `stride`
        // bytes as its size asks for. They're there until the next one.
        unsafe {
            let f = &*self.frame;
            let (width, height) = (f.width as usize & !1, f.height as usize & !1);
            let fits = (2..=4096).contains(&width) && (2..=4096).contains(&height);
            if !fits || !YUV420.contains(&f.format) || f.data[..3].iter().any(|d| d.is_null()) {
                return Err(format!("can't show {}x{} in format {}", f.width, f.height, f.format));
            }
            let row = |plane: usize, y: usize, len: usize| std::slice::from_raw_parts(f.data[plane].offset(y as isize * f.stride[plane] as isize), len);
            let mut light = Vec::with_capacity(width * height);
            (0..height).for_each(|y| light.extend_from_slice(row(0, y, width)));
            let mut color = Vec::with_capacity(width * height / 2);
            for y in 0..height / 2 {
                color.extend(row(1, y, width / 2).iter().zip(row(2, y, width / 2)).flat_map(|(u, v)| [*u, *v]));
            }
            let mut space = 0;
            (self.lib.av_opt_get_int)(self.context, c"colorspace".as_ptr(), 0, &mut space);
            let matrix = match space {
                1 => Matrix::Bt709,
                5 | 6 => Matrix::Bt601,
                _ if width.min(height) <= 576 => Matrix::Bt601,
                _ => Matrix::Bt709,
            };
            Ok(Decoded { width, height, matrix, light, color })
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: they're ours, and it takes ones that are missing.
        unsafe {
            (self.lib.av_frame_free)(&mut self.frame);
            (self.lib.av_packet_free)(&mut self.packet);
            (self.lib.avcodec_free_context)(&mut self.context);
        }
    }
}
