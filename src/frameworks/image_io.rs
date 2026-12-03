/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `ImageIO.framework`
//!
//! Only the subset used by SDL2_image's ImageIO backend is implemented:
//! `CGImageSource` reading of PNG/JPEG (and anything else
//! `Image::from_bytes()` supports) from URLs or data providers.

use super::core_foundation::{cf_string::CFStringRef, CFTypeRef};
use super::core_graphics::cg_data_provider;
use super::core_graphics::cg_image;
use super::core_graphics::cg_image::CGImageRef;
use super::foundation::ns_string;
use crate::dyld::{export_c_func, ConstantExports, FunctionExports, HostConstant};
use crate::fs::GuestPath;
use crate::image::Image;
use crate::mem::GuestUSize;
use crate::objc::{id, msg, nil, objc_classes, ClassExports, HostObject};
use crate::Environment;

pub type CGImageSourceRef = CFTypeRef;
pub type CGImageSourceStatus = i32;
#[allow(dead_code)]
pub const kCGImageStatusUnexpectedType: CGImageSourceStatus = -4;

struct CGImageSourceHostObject {
    /// The raw, still-encoded image file data.
    bytes: Vec<u8>,
}
impl HostObject for CGImageSourceHostObject {}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

// CGImageSource is a CFType-based type; like CGImage, we give it an
// Objective-C class with an unobservable name.
@implementation _touchHLE_CGImageSource: NSObject
@end

};

fn CGImageSourceCreateWithURL(
    env: &mut Environment,
    url: CFTypeRef, // NSURL*
    _options: id,   // CFDictionaryRef, TODO
) -> CGImageSourceRef {
    let path: id = msg![env; url path];
    if path == nil {
        return nil;
    }
    let path = ns_string::to_rust_string(env, path);
    let Ok(bytes) = env.fs.read(GuestPath::new(&path)) else {
        log!(
            "TODO: CGImageSourceCreateWithURL: could not read {:?}",
            path
        );
        return nil;
    };
    let host_object = Box::new(CGImageSourceHostObject {
        bytes: bytes.to_vec(),
    });
    let class = env
        .objc
        .get_known_class("_touchHLE_CGImageSource", &mut env.mem);
    env.objc.alloc_object(class, host_object, &mut env.mem)
}

fn CGImageSourceCreateWithDataProvider(
    env: &mut Environment,
    provider: CFTypeRef, // CGDataProviderRef
    _options: id,        // CFDictionaryRef, TODO
) -> CGImageSourceRef {
    let bytes = cg_data_provider::borrow_bytes(env, provider).to_vec();
    let host_object = Box::new(CGImageSourceHostObject { bytes });
    let class = env
        .objc
        .get_known_class("_touchHLE_CGImageSource", &mut env.mem);
    env.objc.alloc_object(class, host_object, &mut env.mem)
}

fn CGImageSourceCreateImageAtIndex(
    env: &mut Environment,
    source: CGImageSourceRef,
    index: GuestUSize,
    _options: id, // CFDictionaryRef, TODO
) -> CGImageRef {
    if index != 0 {
        log!(
            "TODO: CGImageSourceCreateImageAtIndex: index {} != 0",
            index
        );
    }
    let bytes = &env.objc.borrow::<CGImageSourceHostObject>(source).bytes;
    let Ok(image) = Image::from_bytes(bytes) else {
        return nil;
    };
    cg_image::from_image(env, image)
}

/// Returns the UTI string for the source's data, sniffed from magic bytes.
fn CGImageSourceGetType(env: &mut Environment, source: CGImageSourceRef) -> CFStringRef {
    let bytes = &env.objc.borrow::<CGImageSourceHostObject>(source).bytes;
    let uti = if bytes.starts_with(b"\x89PNG") {
        "public.png"
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        "public.jpeg"
    } else {
        "public.image"
    };
    ns_string::get_static_str(env, uti)
}

fn CGImageSourceCopyPropertiesAtIndex(
    _env: &mut Environment,
    _source: CGImageSourceRef,
    _index: GuestUSize,
    _options: id,
) -> id {
    // SDL_image treats this as optional.
    nil
}

pub const CONSTANTS: ConstantExports = &[(
    "_kCGImageSourceTypeIdentifierHint",
    HostConstant::NSString("public.image"),
)];

pub const FUNCTIONS: FunctionExports = &[
    export_c_func!(CGImageSourceCreateWithURL(_, _)),
    export_c_func!(CGImageSourceCreateWithDataProvider(_, _)),
    export_c_func!(CGImageSourceCreateImageAtIndex(_, _, _)),
    export_c_func!(CGImageSourceGetType(_)),
    export_c_func!(CGImageSourceCopyPropertiesAtIndex(_, _, _)),
];

pub const DYLIB: crate::dyld::HostDylib = crate::dyld::HostDylib {
    path: "/System/Library/Frameworks/ImageIO.framework/ImageIO",
    aliases: &[],
    class_exports: &[CLASSES],
    constant_exports: &[CONSTANTS],
    function_exports: &[FUNCTIONS],
};
