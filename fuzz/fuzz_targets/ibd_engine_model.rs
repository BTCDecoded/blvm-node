#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../../tests/common/ibd_engine_model.rs"]
mod ibd_engine_model;

fuzz_target!(|data: &[u8]| {
    ibd_engine_model::run_fuzz_program(data);
});
