//! Remote terminal: protocol controller (viewer/CLI side), Windows host
//! executor and the viewer panel.
#[cfg(all(feature = "controller", windows))]
mod controller;
#[cfg(all(feature = "controller", windows))]
pub(crate) use controller::Controller;
#[cfg(all(feature = "host", windows))]
mod host;
#[cfg(all(feature = "host", windows))]
pub(crate) use host::Host;
#[cfg(all(feature = "controller", windows))]
pub(crate) mod ui;
#[cfg(all(feature = "controller", windows))]
pub(crate) mod window;
