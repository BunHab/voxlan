//! The H.264 decoder that comes with Windows. N editions don't have it, and get JPEGs instead.

use super::yuv::Planes;
use jpeg_encoder::{Encoder, ImageBuffer, JpegColorType, SamplingFactor};
use rune::NativeSurface;
use rune::native_surface::{ByteFrame, ColorInfo, Format, Matrix};
use std::ffi::c_void;
use std::mem::{ManuallyDrop, transmute};
use std::ptr;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{HRESULT, Interface, PCSTR, Result, s, w};

type Make = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type MakeBuffer = unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT;

/// From `mfplat.dll`, looked up by hand so that voxlan starts without it as well.
#[derive(Clone, Copy)]
struct Plat {
    sample: Make,
    media_type: Make,
    buffer: MakeBuffer,
}

impl Plat {
    unsafe fn load() -> Option<Plat> {
        // SAFETY: these are the documented signatures, and the library stays loaded.
        unsafe {
            let lib = LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let get = |name: PCSTR| GetProcAddress(lib, name);
            let start: unsafe extern "system" fn(u32, u32) -> HRESULT = transmute(get(s!("MFStartup"))?);
            start(MF_VERSION, MFSTARTUP_LITE).ok().ok()?;
            Some(Plat {
                sample: transmute::<unsafe extern "system" fn() -> isize, Make>(get(s!("MFCreateSample"))?),
                media_type: transmute::<unsafe extern "system" fn() -> isize, Make>(get(s!("MFCreateMediaType"))?),
                buffer: transmute::<unsafe extern "system" fn() -> isize, MakeBuffer>(get(s!("MFCreateMemoryBuffer"))?),
            })
        }
    }

    unsafe fn sample(&self, size: u32) -> Result<(IMFSample, IMFMediaBuffer)> {
        // SAFETY: each hands out one reference on success.
        unsafe {
            let (mut sample, mut buffer) = (ptr::null_mut(), ptr::null_mut());
            (self.sample)(&mut sample).ok()?;
            let sample = IMFSample::from_raw(sample);
            (self.buffer)(size, &mut buffer).ok()?;
            let buffer = IMFMediaBuffer::from_raw(buffer);
            sample.AddBuffer(&buffer)?;
            Ok((sample, buffer))
        }
    }
}

/// Belongs to the thread that made it.
pub struct Decoder {
    plat: Plat,
    transform: IMFTransform,
    shape: Option<Shape>,
    count: i64,
}

/// How pictures lie in the decoder's memory.
#[derive(Clone, Copy)]
struct Shape {
    stride: usize,
    rows: usize,
    width: usize,
    height: usize,
    matrix: Matrix,
}

impl Decoder {
    pub fn new() -> Option<Decoder> {
        // SAFETY: plain COM, on a thread of our own.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let plat = Plat::load()?;
            let transform: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER).ok()?;
            // Otherwise it holds on to several pictures.
            transform.GetAttributes().ok()?.SetUINT32(&MF_LOW_LATENCY, 1).ok()?;
            let mut input = ptr::null_mut();
            (plat.media_type)(&mut input).ok().ok()?;
            let input = IMFMediaType::from_raw(input);
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).ok()?;
            transform.SetInputType(0, &input, 0).ok()?;
            let mut decoder = Decoder { plat, transform, shape: None, count: 0 };
            decoder.settle().ok()?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).ok()?;
            Some(decoder)
        }
    }

    /// Takes NV12, in whatever size the pictures turn out to be.
    unsafe fn settle(&mut self) -> Result<()> {
        // SAFETY: plain getters and setters on live objects.
        unsafe {
            let mut i = 0;
            let kind = loop {
                let kind = self.transform.GetOutputAvailableType(0, i)?;
                if kind.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    break kind;
                }
                i += 1;
            };
            self.transform.SetOutputType(0, &kind, 0)?;
            let size = kind.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (coded, rows) = ((size >> 32) as usize, size as u32 as usize);
            let mut area = [0; size_of::<MFVideoArea>()];
            let (width, height) = match kind.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None) {
                Ok(()) => {
                    let area: MFVideoArea = transmute(area);
                    (area.Area.cx as usize, area.Area.cy as usize)
                }
                Err(_) => (coded, rows),
            };
            let stride = kind.GetUINT32(&MF_MT_DEFAULT_STRIDE).map_or(coded, |s| s as i32 as usize);
            let matrix = match kind.GetUINT32(&MF_MT_YUV_MATRIX).map(|m| MFVideoTransferMatrix(m as i32)) {
                Ok(m) if m == MFVideoTransferMatrix_BT601 => Matrix::Bt601,
                Ok(m) if m == MFVideoTransferMatrix_BT709 => Matrix::Bt709,
                _ if width.min(height) <= 576 => Matrix::Bt601,
                _ => Matrix::Bt709,
            };
            let fine = (2..=4096).contains(&width) && (2..=4096).contains(&height) && width <= stride && height <= rows;
            self.shape = fine.then_some(Shape { stride, rows, width: width & !1, height: height & !1, matrix });
            Ok(())
        }
    }

    /// `None` if it wants to see more before it shows anything.
    pub fn decode(&mut self, picture: &[u8]) -> std::result::Result<Option<Decoded>, String> {
        // SAFETY: the buffers are as big as they say.
        unsafe { self.run(picture) }.map_err(|e| e.message())
    }

    unsafe fn run(&mut self, picture: &[u8]) -> Result<Option<Decoded>> {
        // SAFETY: as above.
        unsafe {
            let (sample, buffer) = self.plat.sample(picture.len() as u32)?;
            let mut to = ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            ptr::copy_nonoverlapping(picture.as_ptr(), to, picture.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(picture.len() as u32)?;
            // It only cares that they go up.
            self.count += 1;
            sample.SetSampleTime(self.count * 100_000)?;
            self.transform.ProcessInput(0, &sample, 0)?;
            let mut newest = None;
            loop {
                let (sample, buffer) = self.plat.sample(self.transform.GetOutputStreamInfo(0)?.cbSize)?;
                let mut out = [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(Some(sample)), ..Default::default() }];
                let mut status = 0;
                let done = self.transform.ProcessOutput(0, &mut out, &mut status);
                let [mut out] = out;
                ManuallyDrop::drop(&mut out.pSample);
                ManuallyDrop::drop(&mut out.pEvents);
                match done {
                    Ok(()) => newest = self.copy(&buffer)?.or(newest),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.settle()?,
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(newest),
                    Err(e) => return Err(e),
                }
            }
        }
    }

    unsafe fn copy(&self, buffer: &IMFMediaBuffer) -> Result<Option<Decoded>> {
        let Some(s) = self.shape else { return Ok(None) };
        // SAFETY: only read while it's locked, and no further than there's data.
        unsafe {
            let (mut from, mut len) = (ptr::null_mut(), 0);
            buffer.Lock(&mut from, None, Some(&mut len))?;
            let all = std::slice::from_raw_parts(from, len as usize);
            let decoded = (all.len() >= s.stride * s.rows * 3 / 2).then(|| {
                let (light, color) = all.split_at(s.stride * s.rows);
                let cut = |plane: &[u8], rows| plane.chunks(s.stride).take(rows).flat_map(|r| &r[..s.width]).copied().collect();
                Decoded { width: s.width, height: s.height, matrix: s.matrix, light: cut(light, s.height), color: cut(color, s.height / 2) }
            });
            buffer.Unlock()?;
            Ok(decoded)
        }
    }
}

pub struct Decoded {
    pub width: usize,
    pub height: usize,
    matrix: Matrix,
    light: Vec<u8>,
    color: Vec<u8>,
}

impl Decoded {
    pub fn show(&self, on: &NativeSurface, id: u64) {
        let color = ColorInfo { matrix: self.matrix, ..Default::default() };
        let planes = [self.light.clone(), self.color.clone()];
        let _ = on.push_bytes(ByteFrame { width: self.width as u32, height: self.height as u32, format: Format::Nv12Video, color, planes }, id);
    }

    pub fn planes(&self) -> Planes<'_> {
        Planes::nv12(self.width, self.height, &self.light, &self.color)
    }

    /// For programs that can't do better.
    pub fn jpeg(&self) -> Option<Vec<u8>> {
        let mut out = vec![];
        let mut encoder = Encoder::new(&mut out, 80);
        encoder.set_sampling_factor(SamplingFactor::F_2_2);
        encoder.encode_image(self).ok()?;
        Some(out)
    }
}

impl ImageBuffer for &Decoded {
    fn get_jpeg_color_type(&self) -> JpegColorType {
        JpegColorType::Ycbcr
    }

    fn width(&self) -> u16 {
        self.width as u16
    }

    fn height(&self) -> u16 {
        self.height as u16
    }

    /// Video leaves some room at both ends, JPEGs don't.
    fn fill_buffers(&self, y: u16, to: &mut [Vec<u8>; 4]) {
        let y = y as usize;
        let light = &self.light[y * self.width..][..self.width];
        to[0].extend(light.iter().map(|l| ((*l as i32 - 16) * 255 / 219).clamp(0, 255) as u8));
        let tint = |c: u8| ((c as i32 - 128) * 255 / 224 + 128).clamp(0, 255) as u8;
        for c in self.color[y / 2 * self.width..][..self.width].as_chunks::<2>().0 {
            to[1].extend([tint(c[0]); 2]);
            to[2].extend([tint(c[1]); 2]);
        }
    }
}
