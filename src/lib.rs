#[cfg(not(target_os = "linux"))]
compile_error!("headroom supports only Linux in this release");

pub mod core;
pub mod linux;
