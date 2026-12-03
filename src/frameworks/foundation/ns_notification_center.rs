/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `NSNotificationCenter`.

use super::ns_notification::NSNotificationName;
use super::ns_string;

use crate::abi::CallFromHost;
use crate::abi::GuestFunction;
use crate::objc::{
    id, msg, msg_class, msg_send, nil, objc_classes, release, retain, ClassExports, HostObject,
    NSZonePtr, SEL,
};
use std::borrow::Cow;
use std::collections::HashMap;

#[derive(Default)]
pub struct State {
    default_center: Option<id>,
}

#[derive(Clone)]
struct Observer {
    observer: id,
    selector: SEL,
    object: id,
}

/// Registration token for an observer added via
/// `addObserverForName:object:queue:usingBlock:`. The token is an object whose
/// host object records the block to invoke, so `removeObserver:` can find it.
struct BlockObserver {
    token: id,
    name: Option<Cow<'static, str>>,
    block: id,
    object: id,
}

struct NSNotificationBlockObserverHostObject {
    block: id,
    /// Retained because the guest is allowed to release the source object
    /// after registering; we keep it alive for equality matching.
    #[allow(dead_code)]
    object: id,
}
impl HostObject for NSNotificationBlockObserverHostObject {}

struct NSNotificationCenterHostObject {
    observers: HashMap<Option<Cow<'static, str>>, Vec<Observer>>,
    block_observers: Vec<BlockObserver>,
}
impl HostObject for NSNotificationCenterHostObject {}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation NSNotificationCenter: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(NSNotificationCenterHostObject {
        observers: HashMap::new(),
        block_observers: Vec::new(),
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

+ (id)defaultCenter {
    if let Some(c) = env.framework_state.foundation.ns_notification_center.default_center {
        c
    } else {
        let new: id = msg![env; this new];
        env.framework_state.foundation.ns_notification_center.default_center = Some(new);
        new
    }
}

- (())dealloc {
    let observers = std::mem::take(
        &mut env.objc.borrow_mut::<NSNotificationCenterHostObject>(this).observers,
    );
    for observer in observers.values().flatten() {
        release(env, observer.object);
    }
    let block_observers = std::mem::take(
        &mut env.objc.borrow_mut::<NSNotificationCenterHostObject>(this).block_observers,
    );
    for BlockObserver { token, .. } in block_observers {
        release(env, token);
    }
    env.objc.dealloc_object(this, &mut env.mem);
}

- (())addObserver:(id)observer
         selector:(SEL)selector
             name:(NSNotificationName)name
           object:(id)object {
    let name = if name != nil {
        // Usually a static string, so no real copy will happen
        Some(ns_string::to_rust_string(env, name))
    } else {
        None
    };

    log_dbg!(
        "[(NSNotificationCenter*){:?} addObserver:{:?} selector:{:?} name:{:?} object:{:?}",
        this,
        observer,
        selector,
        name,
        object,
    );

    // When adding an observer, only the object is retained so it doesn't get
    // deallocated before the notification is delivered. Some apps, such as
    // Dungeon Hunter 2, rely on this being the case.
    // The observer is not retained to avoid retain cycles.
    // https://stackoverflow.com/a/36582937
    // While not explicitly stated by the documentation, there's a paragraph
    // that hints at this behavior:
    // "If your app targets iOS 9.0 and later or macOS 10.11 and later, you do
    // not need to unregister an observer that you created with this function.
    // If you forget or are unable to remove an observer, the system cleans up
    // the next time it would have posted to it."
    // https://developer.apple.com/documentation/foundation/notificationcenter/addobserver(_:selector:name:object:)?language=objc
    // Implying that prior to these versions, it's unsafe to not remove an
    // observer. It's been observed that some apps expect and rely on this
    // behavior, such as Marmalade SDK games that use the Movie Player
    // (Pandemonium and COD Zombies, for example).

    retain(env, object);

    let host_obj = env.objc.borrow_mut::<NSNotificationCenterHostObject>(this);
    host_obj.observers.entry(name).or_default().push(Observer {
        observer,
        selector,
        object,
    });
}

- (id)addObserverForName:(NSNotificationName)name
                  object:(id)object
                   queue:(id)queue
              usingBlock:(id)block {
    let name = if name != nil {
        // Usually a static string, so no real copy will happen
        Some(ns_string::to_rust_string(env, name))
    } else {
        None
    };

    log_dbg!(
        "[(NSNotificationCenter*){:?} addObserverForName:{:?} object:{:?} queue:{:?} usingBlock:{:?}",
        this,
        name,
        object,
        queue,
        block,
    );

    // We do not model operation queues; the queue is where the block would be
    // scheduled in real Cocoa. Invoking it synchronously matches the common
    // case where the posting thread is the main thread, which is the thread
    // that SDL uses.
    if queue != nil {
        log_dbg!("addObserverForName:...: ignoring non-nil queue {:?}", queue);
    }

    // The token is an opaque NSObject; its class is unimportant, it is only
    // used as an identifier by the guest. `this` is the center *instance*
    // here, not a class, so it can't be used with alloc_object.
    let token_class: id = env.objc.get_class("NSObject", false, &env.mem).unwrap();
    let token: id = env.objc.alloc_object(
        token_class,
        Box::new(NSNotificationBlockObserverHostObject { block, object }),
        &mut env.mem,
    );

    retain(env, object);
    retain(env, block);

    let host_obj = env.objc.borrow_mut::<NSNotificationCenterHostObject>(this);
    host_obj.block_observers.push(BlockObserver {
        token,
        name,
        block,
        object,
    });

    token
}

- (())removeObserver:(id)observer {
    msg![env; this removeObserver:observer name:nil object:nil]
}

- (())removeObserver:(id)observer
                name:(NSNotificationName)name
              object:(id)object {
    assert!(observer != nil); // TODO

    let name = if name == nil {
        None
    } else {
        // Usually a static string, so no real copy will happen
        Some(ns_string::to_rust_string(env, name))
    };

    log_dbg!(
        "[(NSNotificationCenter*){:?} removeObserver:{:?} name:{:?} object:{:?}",
        this,
        observer,
        name,
        object,
    );

    // TODO: is this the correct behaviour, can an observer be registered
    // several times?
    let mut removed_observers = Vec::new();
    let mut removed_block_observer_tokens = Vec::new();

    let host_obj = env.objc.borrow_mut::<NSNotificationCenterHostObject>(this);
    if name.is_some() {
        if let Some(observers) = host_obj.observers.get_mut(&name) {
            remove_observers_internal(observers, &mut removed_observers, observer, object);
        }
    } else {
        for observers in host_obj.observers.values_mut() {
            remove_observers_internal(observers, &mut removed_observers, observer, object);
        }
    };

    // Also remove block-based observers matching by token (the value returned
    // from addObserverForName:object:queue:usingBlock:).
    host_obj.block_observers.retain(|block_observer| {
        if block_observer.token == observer
            && (object == nil || object == block_observer.object)
            && (name.is_none() || name == block_observer.name)
        {
            removed_block_observer_tokens.push(block_observer.token);
            false
        } else {
            true
        }
    });

    for removed_observer in removed_observers {
        release(env, removed_observer.object);
    }
    for token in removed_block_observer_tokens {
        release(env, token);
    }
}

- (())postNotification:(id)notification {
    log_dbg!(
        "[(NSNotificationCenter*){:?} postNotification:{:?}]",
        this,
        notification,
    );

    let name: id = msg![env; notification name];
    // Usually a static string, so no real copy will happen
    let name = ns_string::to_rust_string(env, name);

    let notification_poster: id = msg![env; notification object];

    log_dbg!("Notification is a {:?} posted by {:?}", name, notification_poster);

    let host_obj = env.objc.borrow_mut::<NSNotificationCenterHostObject>(this);
    let mut observers = host_obj
        .observers
        .get(&Some(name.clone()))
        .cloned()
        .unwrap_or_default();
    if let Some(nameless_observers) = host_obj.observers.get(&None) {
        observers.extend(nameless_observers.iter().cloned());
    }
    for Observer { observer, selector, object } in observers {
        // The object argument is a filter for which notification sources the
        // observer is interested in.
        if object != nil && notification_poster != object {
            continue;
        }

        log_dbg!(
            "Notification {:?} observed, sending {:?} message to {:?}",
            notification,
            selector.as_str(&env.mem),
            observer
        );

        // In some cases, observer could be removed during the
        // processing of the notification, effectively releasing it.
        // (This is happening with Spore Origins)
        // We need to retain it for correctness.
        retain(env, observer);
        // Signature should be `- (void)notification:(NSNotification *)notif`.
        let _: () = msg_send(env, (observer, selector, notification));
        release(env, observer);
    }

    // Deliver to block-based observers. Matching happens on the name and the
    // posting object.
    let block_observers: Vec<(id, id)> = {
        let host_obj = env.objc.borrow::<NSNotificationCenterHostObject>(this);
        host_obj
            .block_observers
            .iter()
            .filter(|block_observer| {
                block_observer.name.is_none()
                    || block_observer.name.as_deref() == Some(&name)
            })
            .filter(|block_observer| {
                block_observer.object == nil || block_observer.object == notification_poster
            })
            .map(|block_observer| (block_observer.token, block_observer.block))
            .collect()
    };
    for (token, block) in block_observers {
        log_dbg!(
            "Notification {:?} observed by block observer {:?}, invoking block {:?}",
            notification,
            token,
            block
        );
        let host = env
            .objc
            .borrow::<NSNotificationBlockObserverHostObject>(token);
        debug_assert_eq!(host.block, block);
        // Block invocation follows the same convention as dispatch_async etc.
        // (see libc::dispatch): the block's invoke function is at byte offset
        // 12 and takes the block itself as the first argument, plus the
        // notification as the argument of `^(NSNotification *note)`.
        let invoke: GuestFunction = env.mem.read(block.cast::<GuestFunction>() + 3);
        let (): () = invoke.call_from_host(env, (block, notification));
    }
}
- (())postNotificationName:(NSNotificationName)name
                    object:(id)object {
    msg![env; this postNotificationName:name
                                 object:object
                               userInfo:nil]
}
- (())postNotificationName:(NSNotificationName)name
                    object:(id)object
                  userInfo:(id)user_info { // NSDictionary*
    let notification: id = msg_class![env; NSNotification alloc];
    let notification: id = msg![env; notification initWithName:name
                                                        object:object
                                                      userInfo:user_info];
    let _: () = msg![env; this postNotification:notification];
    release(env, notification);
}

@end

};

/// A helper function to populate `removed_observers` with observers
/// removed from `observers` based on `observer` and `object` criteria.
fn remove_observers_internal(
    observers: &mut Vec<Observer>,
    removed_observers: &mut Vec<Observer>,
    observer: id,
    object: id,
) {
    let mut i = 0;
    while i < observers.len() {
        if observers[i].observer == observer && (object == nil || object == observers[i].object) {
            removed_observers.push(observers.swap_remove(i));
        } else {
            i += 1;
        }
    }
}
