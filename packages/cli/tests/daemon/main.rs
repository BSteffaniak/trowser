//! The daemon as a process: commands, signals and what is left when it ends.
#![cfg(unix)]

mod harness;
#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
mod settle;
mod stop;
#[cfg(any(feature = "native-scripts", feature = "native-scripts-quickjs"))]
mod tabs;
