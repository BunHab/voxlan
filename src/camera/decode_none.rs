//! For systems without an H.264 decoder that's always there. Phones send those JPEGs.

use super::yuv::Planes;
use rune::NativeSurface;

pub enum Decoder {}
pub enum Decoded {}

impl Decoder {
    pub fn new() -> Option<Decoder> {
        None
    }

    pub fn decode(&mut self, _: &[u8]) -> Result<Option<Decoded>, String> {
        match *self {}
    }
}

impl Decoded {
    pub fn show(&self, _: &NativeSurface, _: u64) {
        match *self {}
    }

    pub fn jpeg(&self) -> Option<Vec<u8>> {
        match *self {}
    }

    pub fn planes(&self) -> Planes<'_> {
        match *self {}
    }
}
