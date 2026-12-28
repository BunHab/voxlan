//! Serves the camera at http://127.0.0.1:47802/camera so OBS (and its virtual camera) can use
//! it. Browsers, which is what OBS has inside, get a page that shows the phone's video as it is.
//! Everything else gets JPEGs one after the other. Only this computer can connect.

use crate::link::host::{Feed, Strip};
use std::io::{self, BufRead, BufReader, Read, Write};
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
}

impl Drop for Web {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
    }
}

fn serve(c: &TcpStream, port: u16, feed: &Feed, stop: &AtomicBool) -> io::Result<()> {
    c.set_read_timeout(Some(Duration::from_secs(5)))?;
    c.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut lines = BufReader::new(c.take(8192)).lines();
    let request = lines.next().transpose()?.unwrap_or_default();
    let (mut host, mut browser) = (String::new(), false);
    for line in lines {
        let line = line?;
        if line.is_empty() {
            break;
        }
        match line.split_once(':') {
            Some((k, v)) if k.eq_ignore_ascii_case("host") => host = v.trim().to_owned(),
            Some((k, v)) if k.eq_ignore_ascii_case("accept") => browser = v.contains("text/html"),
            _ => {}
        }
    }
    c.set_nodelay(true)?;
    let mut c = c;
    // A web page could point its own domain at 127.0.0.1 to peek; its Host header gives it away.
    let local = host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}");
    match request.strip_prefix("GET ").and_then(|r| r.split(' ').next()).filter(|_| local) {
        Some("/camera") if browser => {
            const PAGE: &str = include_str!("web.html");
            write!(
                c,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{PAGE}",
                PAGE.len()
            )
        }
        Some("/camera" | "/camera.jpeg") => jpegs(c, feed, stop),
        Some("/camera.film") => film(c, feed, stop),
        _ => c.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
    }
}

/// Four bytes for how long the rest is, then one for what it is: 0 and 1 for H.264, with 1 for a
/// picture that stands alone, 2 for a JPEG, and 3 when the camera is off.
fn film(mut c: &TcpStream, feed: &Feed, stop: &AtomicBool) -> io::Result<()> {
    c.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
    let strips = feed.tap();
    let mut out = vec![];
    while !stop.load(Relaxed) {
        let strip = strips.recv_timeout(Duration::from_secs(1));
        let (kind, data) = match strip.as_deref() {
            Ok(Strip::Film { key, data }) => (*key as u8, &data[..]),
            Ok(Strip::Jpeg(data)) => (2, &data[..]),
            // Also how it turns out that nobody is there any more.
            Err(_) if !feed.on() => (3, &[][..]),
            Err(_) => continue,
        };
        out.clear();
        out.extend((data.len() as u32 + 1).to_be_bytes());
        out.push(kind);
        out.extend(data);
        c.write_all(&out)?;
    }
    Ok(())
}

fn jpegs(mut c: &TcpStream, feed: &Feed, stop: &AtomicBool) -> io::Result<()> {
    c.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\n\
          Cache-Control: no-store\r\nConnection: close\r\n\r\n--frame\r\n",
    )?;
    let mut seen = 0;
    while !stop.load(Relaxed) {
        if let Some((n, picture)) = feed.next(seen, Duration::from_secs(1)) {
            seen = n;
            let Some(jpeg) = picture.jpeg() else { continue };
            write!(c, "Content-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len())?;
            c.write_all(&jpeg)?;
            // Browsers only show a frame once they've seen where it ends.
            c.write_all(b"\r\n--frame\r\n")?;
        }
    }
    Ok(())
}
