//! Serves the camera at `http://127.0.0.1:47802/camera` so OBS (and its virtual camera) can use
//! it over loopback with zero extra setup.
//!
//! Endpoints (loopback only, verified via the `Host` header):
//! - `GET /camera` — low-latency HTML5 player for OBS Browser Source (auto-selects WebCodecs
//!   hardware H.264 -> MSE fMP4 H.264 -> host-decoded WebGL NV12/RGBA, or async `ImageBitmap`
//!   for MJPEG, and auto-reconnects across restarts/rotations).
//! - `GET /camera/stream` — framed binary stream of raw [`EncodedFrame`] packets.
//! - `GET /camera/fmp4` — live fragmented MP4 stream for MSE fallback.
//! - `GET /camera/decoded` — host-decoded NV12/RGBA loopback stream for browsers without H.264.
//! - `GET /camera.mjpeg` — classic `multipart/x-mixed-replace` MJPEG stream (also served from
//!   `/camera` when the client explicitly asks for `image/jpeg` or `multipart/x-mixed-replace`).

use super::codec::{VideoCodec, fmp4};
use super::decode::PixelFormat;
use super::feed::Feed;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

const PORT: u16 = 47_802;

pub struct Web {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl Web {
    pub fn start(feed: Arc<Feed>) -> io::Result<Web> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, PORT)).or_else(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))?;
        let port = l.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::Builder::new().name("voxlan-web".into()).spawn(move || {
            for c in l.incoming() {
                if stopped.load(Relaxed) {
                    return;
                }
                let Ok(c) = c else { continue };
                let (feed, stopped) = (feed.clone(), stopped.clone());
                std::thread::spawn(move || {
                    let _ = serve(&c, port, &feed, &stopped);
                    let _ = c.shutdown(Shutdown::Both);
                });
            }
        })?;
        Ok(Web { port, stop })
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/camera", self.port)
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
    }
}

fn serve(c: &TcpStream, port: u16, feed: &Arc<Feed>, stop: &AtomicBool) -> io::Result<()> {
    c.set_read_timeout(Some(Duration::from_secs(5)))?;
    c.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut lines = BufReader::new(c.take(8192)).lines();
    let request = lines.next().transpose()?.unwrap_or_default();
    let mut host = String::new();
    let mut accept = String::new();
    for line in lines {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("host") {
                host = v.trim().to_owned();
            } else if k.eq_ignore_ascii_case("accept") {
                accept = v.trim().to_ascii_lowercase();
            }
        }
    }
    c.set_nodelay(true)?;
    let mut w = BufWriter::with_capacity(64 * 1024, c);
    // A web page could point its own domain at 127.0.0.1 to peek; its Host header gives it away.
    let local = host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}");
    if !local {
        return write_404(&mut w);
    }
    let path = request.split_whitespace().nth(1).unwrap_or("");
    if !request.starts_with("GET ") {
        return write_404(&mut w);
    }
    let path = path.split('?').next().unwrap_or(path);
    match path {
        "/camera" => {
            // Clients like <img> or VLC explicitly requesting raw MJPEG still get it directly.
            let wants_raw_img = (accept.contains("multipart/x-mixed-replace") || accept.starts_with("image/")) && !accept.contains("text/html");
            if wants_raw_img && feed.codec() == Some(VideoCodec::Mjpeg) { serve_mjpeg(&mut w, feed, stop) } else { serve_player_html(&mut w) }
        }
        "/camera/stream" => serve_binary_stream(&mut w, feed, stop),
        "/camera/fmp4" => serve_fmp4(&mut w, feed, stop),
        "/camera/decoded" => serve_decoded(&mut w, feed, stop),
        "/camera.mjpeg" => serve_mjpeg(&mut w, feed, stop),
        _ => write_404(&mut w),
    }
}

fn write_404(w: &mut impl Write) -> io::Result<()> {
    w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
    w.flush()
}

fn serve_player_html(w: &mut impl Write) -> io::Result<()> {
    let body = PLAYER_HTML.as_bytes();
    write!(
        w,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    w.write_all(body)?;
    w.flush()
}

fn serve_binary_stream(w: &mut impl Write, feed: &Feed, stop: &AtomicBool) -> io::Result<()> {
    w.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
    w.flush()?;
    feed.request_keyframe();
    let mut seen = 0;
    let mut hdr = [0u8; 18];
    while !stop.load(Relaxed) {
        let Some((n, frame)) = feed.next_frame(seen, Duration::from_secs(1)) else {
            if !feed.on() {
                return Ok(());
            }
            continue;
        };
        seen = n;
        hdr[0] = frame.codec as u8;
        hdr[1] = u8::from(frame.keyframe);
        hdr[2..4].copy_from_slice(&frame.width.to_be_bytes());
        hdr[4..6].copy_from_slice(&frame.height.to_be_bytes());
        hdr[6..14].copy_from_slice(&frame.pts_us.to_be_bytes());
        hdr[14..18].copy_from_slice(&(frame.data.len() as u32).to_be_bytes());
        w.write_all(&hdr)?;
        w.write_all(&frame.data)?;
        w.flush()?;
    }
    Ok(())
}

fn serve_fmp4(w: &mut impl Write, feed: &Feed, stop: &AtomicBool) -> io::Result<()> {
    w.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
    w.flush()?;
    feed.request_keyframe();
    let mut seen = 0;
    let mut cfg = None;
    let mut base_pts_us: Option<u64> = None;
    let mut last_dts: u64 = 0;
    let mut seq: u32 = 1;
    let mut avcc = Vec::new();
    let mut seg = Vec::new();
    let mut init_dims = (0u16, 0u16);

    while !stop.load(Relaxed) {
        let Some((n, frame)) = feed.next_frame(seen, Duration::from_secs(1)) else {
            if !feed.on() {
                return Ok(());
            }
            continue;
        };
        seen = n;
        if frame.codec != VideoCodec::H264 {
            return Ok(());
        }
        if cfg.is_none() {
            if !frame.keyframe {
                continue;
            }
            let Some(c) = super::codec::H264Config::from_annex_b(&frame.data) else { continue };
            let init = fmp4::init_segment(&c, frame.width, frame.height);
            w.write_all(&init)?;
            w.flush()?;
            cfg = Some(c);
            init_dims = (frame.width, frame.height);
            base_pts_us = Some(frame.pts_us);
        } else if frame.width > 0 && frame.height > 0 && (frame.width, frame.height) != init_dims {
            // Dimensions rotated/changed: end cleanly so the player reconnects with a fresh init segment.
            return Ok(());
        }

        let base = base_pts_us.unwrap_or(frame.pts_us);
        let rel_us = frame.pts_us.saturating_sub(base);
        let dts = (rel_us as u128 * fmp4::TIMESCALE as u128 / 1_000_000) as u64;
        let dts = if seq == 1 { 0 } else { dts.max(last_dts + 1) };
        let dur = if seq == 1 { 1500 } else { (dts - last_dts).clamp(1, 30_000) as u32 };
        last_dts = dts;
        if fmp4::media_segment(seq, dts, dur, frame.keyframe, &frame.data, &mut avcc, &mut seg) {
            w.write_all(&seg)?;
            w.flush()?;
            seq = seq.wrapping_add(1).max(1);
        }
    }
    Ok(())
}

fn serve_decoded(w: &mut impl Write, feed: &Arc<Feed>, stop: &AtomicBool) -> io::Result<()> {
    let _watch = feed.watch_decoded();
    w.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
    w.flush()?;
    feed.request_keyframe();
    let mut seen = 0;
    let mut hdr = [0u8; 14];
    while !stop.load(Relaxed) {
        let Some((n, frame)) = feed.next_decoded(seen, Duration::from_secs(1)) else {
            if !feed.on() {
                return Ok(());
            }
            continue;
        };
        seen = n;
        let fmt = match frame.format {
            PixelFormat::Rgbx => 0u8,
            PixelFormat::Nv12Full => 1u8,
            PixelFormat::Nv12Video => 2u8,
        };
        hdr[0] = fmt;
        hdr[1] = 0;
        hdr[2..4].copy_from_slice(&(frame.width as u16).to_be_bytes());
        hdr[4..6].copy_from_slice(&(frame.height as u16).to_be_bytes());
        hdr[6..10].copy_from_slice(&(frame.planes[0].len() as u32).to_be_bytes());
        hdr[10..14].copy_from_slice(&(frame.planes[1].len() as u32).to_be_bytes());
        w.write_all(&hdr)?;
        w.write_all(&frame.planes[0])?;
        if !frame.planes[1].is_empty() {
            w.write_all(&frame.planes[1])?;
        }
        w.flush()?;
    }
    Ok(())
}

fn serve_mjpeg(w: &mut impl Write, feed: &Feed, stop: &AtomicBool) -> io::Result<()> {
    w.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\n\
          Cache-Control: no-store\r\nConnection: close\r\n\r\n--frame\r\n",
    )?;
    w.flush()?;
    let mut seen = 0;
    while !stop.load(Relaxed) {
        if let Some((n, frame)) = feed.next_frame(seen, Duration::from_secs(1)) {
            seen = n;
            if frame.codec != VideoCodec::Mjpeg {
                return Ok(());
            }
            write!(w, "Content-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", frame.data.len())?;
            w.write_all(&frame.data)?;
            // Browsers only show a frame once they've seen where it ends.
            w.write_all(b"\r\n--frame\r\n")?;
            w.flush()?;
        }
    }
    Ok(())
}

/// Self-contained zero-dependency low-latency player for OBS Browser Source.
const PLAYER_HTML: &str = r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>voxlan camera</title>
<style>
  html, body { margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden; background: transparent; }
  canvas, video { position: fixed; inset: 0; width: 100vw; height: 100vh; object-fit: contain; display: none; }
</style>
</head>
<body>
<canvas id="c2d"></canvas>
<canvas id="cgl"></canvas>
<video id="vid" autoplay muted playsinline></video>
<script>
(() => {
  const c2d = document.getElementById('c2d');
  const ctx = c2d.getContext('2d', { alpha: false, desynchronized: true });
  const cgl = document.getElementById('cgl');
  const vid = document.getElementById('vid');

  function show(el) {
    c2d.style.display = el === c2d ? 'block' : 'none';
    cgl.style.display = el === cgl ? 'block' : 'none';
    vid.style.display = el === vid ? 'block' : 'none';
  }

  function parseSpsCodec(bytes) {
    for (let i = 0; i + 7 < bytes.length; i++) {
      let sc = 0;
      if (bytes[i] === 0 && bytes[i + 1] === 0 && bytes[i + 2] === 1) sc = 3;
      else if (bytes[i] === 0 && bytes[i + 1] === 0 && bytes[i + 2] === 0 && bytes[i + 3] === 1) sc = 4;
      if (sc && (bytes[i + sc] & 0x1f) === 7 && i + sc + 3 < bytes.length) {
        const h = b => b.toString(16).padStart(2, '0');
        return 'avc1.' + h(bytes[i + sc + 1]) + h(bytes[i + sc + 2]) + h(bytes[i + sc + 3]);
      }
    }
    return 'avc1.4d401f';
  }

  async function pickWebCodecsConfig(codec) {
    if (typeof VideoDecoder === 'undefined') return null;
    const tries = [
      { codec, avc: { format: 'annexb' }, optimizeForLatency: true, hardwareAcceleration: 'prefer-hardware' },
      { codec, avc: { format: 'annexb' }, optimizeForLatency: true },
      { codec, optimizeForLatency: true },
    ];
    for (const cfg of tries) {
      try {
        const res = await VideoDecoder.isConfigSupported(cfg);
        if (res && res.supported) return cfg;
      } catch (_) {}
    }
    return null;
  }

  async function runStream() {
    let decoder = null;
    let activeCodec = '';
    let needKey = true;
    let mjpegBusy = false;
    let decodedFrames = 0;
    let decodeErrors = 0;

    const closeDecoder = () => {
      if (decoder) {
        try { decoder.close(); } catch (_) {}
        decoder = null;
      }
      activeCodec = '';
      needKey = true;
    };

    const res = await fetch('/camera/stream', { cache: 'no-store' });
    if (!res.ok || !res.body) throw new Error('stream failed');
    const reader = res.body.getReader();
    let buf = new Uint8Array(0);

    const ensure = async (need) => {
      while (buf.length < need) {
        const { value, done } = await reader.read();
        if (done) return false;
        const next = new Uint8Array(buf.length + value.length);
        next.set(buf);
        next.set(value, buf.length);
        buf = next;
      }
      return true;
    };

    try {
      while (true) {
        if (!(await ensure(18))) break;
        const dv = new DataView(buf.buffer, buf.byteOffset, 18);
        const codec = dv.getUint8(0);
        const flags = dv.getUint8(1);
        const keyframe = (flags & 1) !== 0;
        const ptsUs = Number(dv.getBigUint64(6, false));
        const len = dv.getUint32(14, false);
        if (len > 16 * 1024 * 1024) break;
        if (!(await ensure(18 + len))) break;
        const payload = buf.slice(18, 18 + len);
        buf = buf.subarray(18 + len);

        if (codec === 0) {
          closeDecoder();
          if (mjpegBusy) continue;
          mjpegBusy = true;
          show(c2d);
          createImageBitmap(new Blob([payload], { type: 'image/jpeg' })).then(bmp => {
            if (c2d.width !== bmp.width || c2d.height !== bmp.height) {
              c2d.width = bmp.width;
              c2d.height = bmp.height;
            }
            ctx.drawImage(bmp, 0, 0);
            bmp.close();
          }).catch(() => {}).finally(() => { mjpegBusy = false; });
        } else if (codec === 1) {
          if (needKey && !keyframe) continue;
          if (keyframe) {
            const codecStr = parseSpsCodec(payload);
            const fallbackNow = decodeErrors >= 2 && decodedFrames === 0;
            if (fallbackNow || !decoder || decoder.state !== 'configured' || codecStr !== activeCodec) {
              const cfg = fallbackNow ? null : await pickWebCodecsConfig(codecStr);
              if (!cfg) {
                reader.cancel().catch(() => {});
                closeDecoder();
                const mseType = 'video/mp4; codecs="' + codecStr + '"';
                if (typeof MediaSource !== 'undefined' && MediaSource.isTypeSupported(mseType)) {
                  await runMse(mseType);
                } else {
                  await runDecoded();
                }
                return;
              }
              closeDecoder();
              show(c2d);
              decoder = new VideoDecoder({
                output: frame => {
                  decodedFrames++;
                  decodeErrors = 0;
                  if (c2d.width !== frame.displayWidth || c2d.height !== frame.displayHeight) {
                    c2d.width = frame.displayWidth;
                    c2d.height = frame.displayHeight;
                  }
                  ctx.drawImage(frame, 0, 0);
                  frame.close();
                },
                error: () => { decodeErrors++; needKey = true; }
              });
              decoder.configure(cfg);
              activeCodec = codecStr;
            }
            needKey = false;
          }
          if (!decoder || decoder.state !== 'configured') { needKey = true; continue; }
          if (!keyframe && decoder.decodeQueueSize > 3) { needKey = true; continue; }
          try {
            decoder.decode(new EncodedVideoChunk({
              type: keyframe ? 'key' : 'delta',
              timestamp: ptsUs,
              data: payload,
            }));
          } catch (_) {
            needKey = true;
          }
        }
      }
    } finally {
      closeDecoder();
    }
  }

  async function runMse(mime) {
    show(vid);
    const ms = new MediaSource();
    const url = URL.createObjectURL(ms);
    vid.src = url;
    await new Promise(r => ms.addEventListener('sourceopen', r, { once: true }));
    const sb = ms.addSourceBuffer(mime);
    sb.mode = 'segments';
    const queue = [];
    let appending = false;
    const pump = () => {
      if (appending || sb.updating || !queue.length) return;
      appending = true;
      try { sb.appendBuffer(queue.shift()); } catch (_) { appending = false; }
    };
    sb.addEventListener('updateend', () => {
      appending = false;
      if (vid.buffered.length) {
        const end = vid.buffered.end(vid.buffered.length - 1);
        if (end - vid.currentTime > 0.15) vid.currentTime = Math.max(0, end - 0.03);
        if (end > 8 && !sb.updating) {
          try { sb.remove(0, end - 4); } catch (_) {}
        }
      }
      if (vid.paused) vid.play().catch(() => {});
      pump();
    });
    const res = await fetch('/camera/fmp4', { cache: 'no-store' });
    const reader = res.body.getReader();
    try {
      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
        if (queue.length < 32) queue.push(value);
        pump();
      }
    } finally {
      URL.revokeObjectURL(url);
    }
  }

  async function runDecoded() {
    show(cgl);
    const gl = cgl.getContext('webgl', { alpha: false, antialias: false });
    if (!gl) return;
    const vs = gl.createShader(gl.VERTEX_SHADER);
    gl.shaderSource(vs, 'attribute vec2 p; varying vec2 t; void main(){ t = vec2(p.x*0.5+0.5, 0.5-p.y*0.5); gl_Position = vec4(p,0.0,1.0); }');
    gl.compileShader(vs);
    const fs = gl.createShader(gl.FRAGMENT_SHADER);
    gl.shaderSource(fs, `precision mediump float;
      uniform sampler2D yTex, uvTex; uniform int mode; varying vec2 t;
      void main() {
        if (mode == 0) { gl_FragColor = vec4(texture2D(yTex, t).rgb, 1.0); return; }
        float y = texture2D(yTex, t).r;
        vec2 uv = texture2D(uvTex, t).ra - 0.5;
        if (mode == 2) { y = (y - 16.0/255.0) * 1.16438; }
        vec3 rgb = vec3(y + 1.402*uv.y, y - 0.344136*uv.x - 0.714136*uv.y, y + 1.772*uv.x);
        gl_FragColor = vec4(clamp(rgb, 0.0, 1.0), 1.0);
      }`);
    gl.compileShader(fs);
    const prog = gl.createProgram();
    gl.attachShader(prog, vs); gl.attachShader(prog, fs); gl.linkProgram(prog); gl.useProgram(prog);
    const vb = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, vb);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1,-1, 1,-1, -1,1, 1,1]), gl.STATIC_DRAW);
    const loc = gl.getAttribLocation(prog, 'p');
    gl.enableVertexAttribArray(loc); gl.vertexAttribPointer(loc, 2, gl.FLOAT, false, 0, 0);
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
    const mkTex = (unit, name) => {
      const tex = gl.createTexture();
      gl.activeTexture(gl.TEXTURE0 + unit);
      gl.bindTexture(gl.TEXTURE_2D, tex);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
      gl.uniform1i(gl.getUniformLocation(prog, name), unit);
      return tex;
    };
    const yTex = mkTex(0, 'yTex'), uvTex = mkTex(1, 'uvTex');
    const modeLoc = gl.getUniformLocation(prog, 'mode');

    const res = await fetch('/camera/decoded', { cache: 'no-store' });
    const reader = res.body.getReader();
    let buf = new Uint8Array(0);
    const ensure = async (need) => {
      while (buf.length < need) {
        const { value, done } = await reader.read();
        if (done) return false;
        const next = new Uint8Array(buf.length + value.length);
        next.set(buf); next.set(value, buf.length); buf = next;
      }
      return true;
    };
    while (true) {
      if (!(await ensure(14))) break;
      const dv = new DataView(buf.buffer, buf.byteOffset, 14);
      const fmt = dv.getUint8(0);
      const w = dv.getUint16(2, false);
      const h = dv.getUint16(4, false);
      const p0Len = dv.getUint32(6, false);
      const p1Len = dv.getUint32(10, false);
      if (!(await ensure(14 + p0Len + p1Len))) break;
      const p0 = buf.subarray(14, 14 + p0Len);
      const p1 = buf.subarray(14 + p0Len, 14 + p0Len + p1Len);
      buf = buf.subarray(14 + p0Len + p1Len);
      if (cgl.width !== w || cgl.height !== h) { cgl.width = w; cgl.height = h; gl.viewport(0, 0, w, h); }
      gl.uniform1i(modeLoc, fmt);
      gl.activeTexture(gl.TEXTURE0); gl.bindTexture(gl.TEXTURE_2D, yTex);
      if (fmt === 0) {
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, w, h, 0, gl.RGBA, gl.UNSIGNED_BYTE, p0);
      } else {
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.LUMINANCE, w, h, 0, gl.LUMINANCE, gl.UNSIGNED_BYTE, p0);
        gl.activeTexture(gl.TEXTURE1); gl.bindTexture(gl.TEXTURE_2D, uvTex);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.LUMINANCE_ALPHA, w >> 1, h >> 1, 0, gl.LUMINANCE_ALPHA, gl.UNSIGNED_BYTE, p1);
      }
      gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
    }
  }

  (async function loop() {
    while (true) {
      try { await runStream(); } catch (_) {}
      await new Promise(r => setTimeout(r, 250));
    }
  })();
})();
</script>
</body>
</html>"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::codec::EncodedFrame;

    #[test]
    fn serves_player_html_and_binary_h264_stream_with_host_check() {
        let feed = Arc::new(Feed::default());
        let web = Web::start(feed.clone()).unwrap();
        let port = web.port();

        // Untrusted Host header is rejected to block DNS rebinding.
        let mut bad = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        write!(bad, "GET /camera HTTP/1.1\r\nHost: evil.example\r\n\r\n").unwrap();
        let mut resp = String::new();
        bad.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 404"));

        // Trusted Host receives the HTML5 player.
        let mut ok = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        write!(ok, "GET /camera HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").unwrap();
        let mut html = String::new();
        ok.read_to_string(&mut html).unwrap();
        assert!(html.starts_with("HTTP/1.1 200"));
        assert!(html.contains("VideoDecoder"));

        // Push an H.264 keyframe and verify /camera/stream delivers the 18-byte header + payload.
        let payload = vec![0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x1f, 0, 0, 0, 1, 0x68, 0xee, 0, 0, 0, 1, 0x65, 9, 9];
        feed.put_frame(1, EncodedFrame::h264(payload.clone(), true, 42_000, 1280, 720), None);
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        write!(stream, "GET /camera/stream HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").unwrap();
        let mut reader = BufReader::new(stream);
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        let mut hdr = [0u8; 18];
        reader.read_exact(&mut hdr).unwrap();
        assert_eq!(hdr[0], VideoCodec::H264 as u8);
        assert_eq!(hdr[1], 1);
        assert_eq!(u16::from_be_bytes([hdr[2], hdr[3]]), 1280);
        assert_eq!(u16::from_be_bytes([hdr[4], hdr[5]]), 720);
        assert_eq!(u64::from_be_bytes(hdr[6..14].try_into().unwrap()), 42_000);
        let len = u32::from_be_bytes(hdr[14..18].try_into().unwrap()) as usize;
        let mut got = vec![0u8; len];
        reader.read_exact(&mut got).unwrap();
        assert_eq!(got, payload);

        // /camera/fmp4 emits ftyp + moov + moof + mdat for MSE fallback.
        let mut fmp4_stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        fmp4_stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        write!(fmp4_stream, "GET /camera/fmp4 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").unwrap();
        let mut fmp4_reader = BufReader::new(fmp4_stream);
        loop {
            let mut line = String::new();
            fmp4_reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        let mut box_hdr = [0u8; 8];
        fmp4_reader.read_exact(&mut box_hdr).unwrap();
        assert_eq!(&box_hdr[4..8], b"ftyp");
        let ftyp_len = u32::from_be_bytes(box_hdr[0..4].try_into().unwrap()) as usize;
        let mut rest = vec![0u8; ftyp_len - 8];
        fmp4_reader.read_exact(&mut rest).unwrap();
        fmp4_reader.read_exact(&mut box_hdr).unwrap();
        assert_eq!(&box_hdr[4..8], b"moov");
        let moov_len = u32::from_be_bytes(box_hdr[0..4].try_into().unwrap()) as usize;
        let mut moov_rest = vec![0u8; moov_len - 8];
        fmp4_reader.read_exact(&mut moov_rest).unwrap();
        fmp4_reader.read_exact(&mut box_hdr).unwrap();
        assert_eq!(&box_hdr[4..8], b"moof");

        // /camera/decoded activates wants_decoded() and streams NV12 planes.
        let mut dec_stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        dec_stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        write!(dec_stream, "GET /camera/decoded HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").unwrap();
        let start = std::time::Instant::now();
        while !feed.wants_decoded() {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
        feed.put_decoded(Arc::new(crate::camera::decode::DecodedFrame {
            width: 4,
            height: 2,
            format: PixelFormat::Nv12Full,
            planes: [vec![128; 8], vec![64; 4]],
        }));
        let mut dec_reader = BufReader::new(dec_stream);
        loop {
            let mut line = String::new();
            dec_reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        let mut dhdr = [0u8; 14];
        dec_reader.read_exact(&mut dhdr).unwrap();
        assert_eq!(dhdr[0], 1); // Nv12Full
        assert_eq!(u16::from_be_bytes([dhdr[2], dhdr[3]]), 4);
        assert_eq!(u16::from_be_bytes([dhdr[4], dhdr[5]]), 2);
        assert_eq!(u32::from_be_bytes(dhdr[6..10].try_into().unwrap()), 8);
        assert_eq!(u32::from_be_bytes(dhdr[10..14].try_into().unwrap()), 4);
        let mut planes = vec![0u8; 12];
        dec_reader.read_exact(&mut planes).unwrap();
        assert_eq!(&planes[..8], &[128; 8]);
        assert_eq!(&planes[8..], &[64; 4]);
    }
}
