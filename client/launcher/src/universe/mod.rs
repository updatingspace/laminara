//! Updating Universe: rules, pictures and storage behind the "Сумерки" interface.
//! Everything here is independent of the window.

pub mod album;
pub mod avatar;
pub mod backdrop;
pub mod dusk;
pub mod early;
#[cfg(any(test, feature = "demo"))]
pub mod mock;
pub mod prefs;
pub mod reduced;
pub mod rules;
pub mod shaders;
pub mod skin;
