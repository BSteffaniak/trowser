//! The daemon as a process: commands, signals and what is left when it ends.
#![cfg(unix)]

#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
mod chromium;
#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
mod fallback;
mod harness;
#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
mod memory;
mod own;
#[cfg(feature = "native")]
mod private;
#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
mod settle;
mod stop;
#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
mod stuck;
#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
mod tabs;
