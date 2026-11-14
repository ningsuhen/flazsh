#![cfg_attr(all(feature = "module", not(test)), no_std)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod codec;
mod ffi;
pub use ffi::{FlazshFrame, FlazshSlice};

#[cfg(all(feature = "module", not(test), not(panic = "abort")))]
compile_error!("module feature requires cargo rustc -- -C panic=abort");

#[cfg(all(feature = "module", not(test)))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    unsafe extern "C" {
        fn abort() -> !;
    }
    // Input validation returns Status. This is only a final invariant fail-stop;
    // unwinding into zsh's C stack is never permitted.
    unsafe { abort() }
}

#[cfg(test)]
mod tests;
