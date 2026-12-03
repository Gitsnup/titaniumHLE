/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `cxxabi.h`
//!
//! Resources:
//! - [Itanium C++ ABI specification](https://itanium-cxx-abi.github.io/cxx-abi/abi.html#dso-dtor-runtime-api)

use crate::abi::GuestFunction;
use crate::dyld::{export_c_func, FunctionExports};
use crate::mem::MutVoidPtr;
use crate::Environment;

fn __cxa_atexit(
    _env: &mut Environment,
    func: GuestFunction, // void (*func)(void *)
    p: MutVoidPtr,
    d: MutVoidPtr,
) -> i32 {
    // TODO: when this is implemented, make sure it's properly compatible with
    // C atexit.
    log!(
        "TODO: __cxa_atexit({:?}, {:?}, {:?}) (unimplemented)",
        func,
        p,
        d
    );
    0 // success
}

fn __cxa_finalize(_env: &mut Environment, d: MutVoidPtr) {
    log!("TODO: __cxa_finalize({:?}) (unimplemented)", d);
}

fn ___Unwind_SjLj_Register(_env: &mut Environment, _context: MutVoidPtr) {
    // SJLJ exception bookkeeping. We don't implement exception unwinding, so
    // this only needs to be a no-op as long as no exception is thrown.
    log_dbg!("TODO: __Unwind_SjLj_Register() (unimplemented)");
}

fn ___Unwind_SjLj_Unregister(_env: &mut Environment, _context: MutVoidPtr) {
    log_dbg!("TODO: __Unwind_SjLj_Unregister() (unimplemented)");
}

fn ___Unwind_SjLj_Resume(_env: &mut Environment, _context: MutVoidPtr) -> ! {
    panic!("An exception tried to unwind, which is unimplemented! (SjLj resume)");
}

pub const FUNCTIONS: FunctionExports = &[
    export_c_func!(__cxa_atexit(_, _, _)),
    export_c_func!(__cxa_finalize(_)),
    export_c_func!(___Unwind_SjLj_Register(_)),
    export_c_func!(___Unwind_SjLj_Unregister(_)),
];
