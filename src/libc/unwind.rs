/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! SJLJ (setjmp/longjmp) exception-unwinding runtime helpers from libgcc.
//!
//! armv7 iPhone OS binaries built with LLVM's SJLJ exception model call these
//! from every function with a `try` block, to register/unregister a per-call
//! `__jbuf` call-frame context. Registering is a no-op for us: our personality
//! routines never initiate SJLJ unwinding, so the context is only ever used
//! (via `__Unwind_SjLj_Resume`) if the guest itself throws, which we can't
//! support yet.
//!
//! Resources:
//! - [LLVM libcxxabi SJLJ unwinder](https://github.com/llvm/llvm-project/blob/main/libcxxabi/src/unwind/Unwind-sjlj.c)

use crate::dyld::{export_c_func, FunctionExports};
use crate::mem::MutVoidPtr;
use crate::Environment;

fn _Unwind_SjLj_Register(_env: &mut Environment, context: MutVoidPtr) {
    log_dbg!(
        "TODO: __Unwind_SjLj_Register({:?}) (unimplemented, ignored)",
        context
    );
}

fn _Unwind_SjLj_Unregister(_env: &mut Environment, context: MutVoidPtr) {
    log_dbg!(
        "TODO: __Unwind_SjLj_Unregister({:?}) (unimplemented, ignored)",
        context
    );
}

/// `__Unwind_SjLj_Resume` continues unwinding at the landing pad recorded in
/// the exception context. Reaching this means the guest is propagating an
/// exception, which we can't support until the SJLJ unwinder is implemented.
fn _Unwind_SjLj_Resume(_env: &mut Environment, exception: MutVoidPtr) {
    log!(
        "TODO: __Unwind_SjLj_Resume({:?}) (unimplemented)",
        exception
    );
    panic!("__Unwind_SjLj_Resume: guest SJLJ unwinding is not implemented")
}

pub const FUNCTIONS: FunctionExports = &[
    export_c_func!(_Unwind_SjLj_Register(_)),
    export_c_func!(_Unwind_SjLj_Unregister(_)),
    export_c_func!(_Unwind_SjLj_Resume(_)),
];
