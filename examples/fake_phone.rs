//! A phone that hums. Handy for trying the receiving side without a second device:
//! `VOXLAN_HOME=/tmp/fake cargo run --example fake_phone`

use std::io::BufRead;
use std::sync::Arc;
use std::time::{Duration, Instant};
use voxlan::link::sender::{Phase, Sender};
use voxlan::link::{FRAME, FRAME_MS, RATE};
use voxlan::store::Store;

fn main() {
    let phone = Arc::new(Sender::start(Store::open(), "Fake phone", true, Arc::new(|| {})));
    let p = phone.clone();
    std::thread::spawn(move || {
        for _ in std::io::stdin().lock().lines() {
            p.approve();
        }
    });
    let start = Instant::now();
    let mut last = None;
    let mut block = 0u64;
    loop {
        let tone: Vec<f32> =
            (0..FRAME as u64).map(|i| ((block * FRAME as u64 + i) as f32 / RATE as f32 * 440.0 * std::f32::consts::TAU).sin() * 0.25).collect();
        phone.push_audio(&tone);
        let phase = phone.status().phase;
        if last.as_ref() != Some(&phase) {
            match &phase {
                Phase::Pairing { code, ours: false, .. } => println!("code {code}, press return if it matches"),
                p => println!("{p:?}"),
            }
            last = Some(phase);
        }
        block += 1;
        std::thread::sleep((start + Duration::from_millis(FRAME_MS * block)).saturating_duration_since(Instant::now()));
    }
}
