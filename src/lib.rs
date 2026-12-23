pub mod app;
pub mod audio;
pub mod camera;
pub mod engine;
pub mod link;
pub mod store;
mod view;

#[cfg(target_os = "android")]
mod android;

#[cfg(target_os = "android")]
rune::android_main!(app::start);
