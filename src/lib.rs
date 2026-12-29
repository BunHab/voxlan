pub mod app;
pub mod audio;
mod battery;
pub mod camera;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
mod desk;
pub mod engine;
pub mod link;
pub mod news;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod startup;
pub mod store;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod update;
mod view;

#[cfg(target_os = "android")]
mod android;

#[cfg(target_os = "android")]
rune::android_main!(app::start);
