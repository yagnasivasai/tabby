use napi::bindgen_prelude::{Buffer, Uint8Array};
use napi_derive::napi;

mod terminal;

#[napi]
pub fn fill_buffer(mut destination: Buffer, value: u8) {
    destination.fill(value);
}

#[napi]
pub fn fill_uint8_array(mut destination: Uint8Array, value: u8) {
    // The probe supplies an ordinary ArrayBuffer. No JS runs during this call.
    unsafe { destination.as_mut().fill(value) };
}
