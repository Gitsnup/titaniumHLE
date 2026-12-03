/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! 64-bit integer arithmetic helpers from compiler-rt/libgcc.
//!
//! armv7 has no hardware instructions for 64-bit division, so C code that
//! divides 64-bit integers calls out to these compiler-provided helpers. Apps
//! compiled for iOS link against them without any explicit dependency on
//! libgcc, so we provide them as part of libSystem, like Apple does.

use crate::dyld::{export_c_func_aliased, FunctionExports};
use crate::Environment;

fn udivdi3(_env: &mut Environment, a: u64, b: u64) -> u64 {
    a.checked_div(b).unwrap_or(0)
}
fn umoddi3(_env: &mut Environment, a: u64, b: u64) -> u64 {
    a.checked_rem(b).unwrap_or(0)
}
fn divdi3(_env: &mut Environment, a: i64, b: i64) -> i64 {
    a.checked_div(b).unwrap_or(0)
}
fn moddi3(_env: &mut Environment, a: i64, b: i64) -> i64 {
    a.checked_rem(b).unwrap_or(0)
}

fn udivsi3(_env: &mut Environment, a: u32, b: u32) -> u32 {
    a.checked_div(b).unwrap_or(0)
}
fn umodsi3(_env: &mut Environment, a: u32, b: u32) -> u32 {
    a.checked_rem(b).unwrap_or(0)
}
fn divsi3(_env: &mut Environment, a: i32, b: i32) -> i32 {
    a.checked_div(b).unwrap_or(0)
}
fn modsi3(_env: &mut Environment, a: i32, b: i32) -> i32 {
    a.checked_rem(b).unwrap_or(0)
}

pub const FUNCTIONS: FunctionExports = &[
    // The compiler emits the two-underscore names, which acquire one more
    // leading underscore as a Mach-O symbol.
    export_c_func_aliased!("__udivdi3", udivdi3(_, _)),
    export_c_func_aliased!("__umoddi3", umoddi3(_, _)),
    export_c_func_aliased!("__divdi3", divdi3(_, _)),
    export_c_func_aliased!("__moddi3", moddi3(_, _)),
    export_c_func_aliased!("__udivsi3", udivsi3(_, _)),
    export_c_func_aliased!("__umodsi3", umodsi3(_, _)),
    export_c_func_aliased!("__divsi3", divsi3(_, _)),
    export_c_func_aliased!("__modsi3", modsi3(_, _)),
];
