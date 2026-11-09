#![no_std]
#[cfg(feature = "enabled")]
pub fn value() -> usize { 7 }
#[cfg(not(feature = "enabled"))]
pub fn value() -> usize { 0 }
