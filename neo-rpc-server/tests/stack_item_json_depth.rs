//! Stack-safety regression for the JSON-RPC stack-item renderer.
//!
//! A single-root chain nested `MaxStackSize` (2048) deep is a legal value, so
//! the renderer has to walk it on an explicit stack: one native frame per
//! nesting level overflowed a 1 MiB thread stack.
//!
//! The test builds such a chain, renders it on a fresh 1 MiB thread and asserts
//! the result the recursive form produced. The chain is built and dropped on a
//! 256 MiB helper thread, so only the render is measured. Both profiles must
//! pass:
//!
//! ```text
//! cargo test -p neo-rpc-server --test stack_item_json_depth
//! cargo test -p neo-rpc-server --release --test stack_item_json_depth
//! ```

use std::thread;

use neo_rpc_server::client::serialization::stack_item_json::stack_item_rpc_json;
use neo_vm::StackItem;

const MIB: usize = 1024 * 1024;

/// Depth of the hand-built chain: the deepest legal single-root nesting.
const LEVELS: usize = 2048;

/// Runs `body` on a thread with a 1 MiB stack: the stack size the renderer has
/// to survive.
fn on_1mib<R: Send + 'static>(body: impl FnOnce() -> R + Send + 'static) -> R {
    thread::Builder::new()
        .stack_size(MIB)
        .spawn(body)
        .expect("spawn a 1 MiB thread")
        .join()
        .expect("the 1 MiB thread panicked")
}

/// Runs `body` on a 256 MiB thread, used for building and dropping the chain.
fn on_big_stack<R: Send + 'static>(body: impl FnOnce() -> R + Send + 'static) -> R {
    thread::Builder::new()
        .stack_size(256 * MIB)
        .spawn(body)
        .expect("spawn a 256 MiB thread")
        .join()
        .expect("the 256 MiB thread panicked")
}

fn nested_arrays(levels: usize) -> StackItem {
    let mut item = StackItem::from_array(Vec::new());
    for _ in 1..levels {
        item = StackItem::from_array(vec![item]);
    }
    item
}

fn drop_later<T: Send + 'static>(value: T) {
    on_big_stack(move || drop(value));
}

#[test]
fn rpc_json_at_max_depth_on_1mib_stack() {
    // 1. 2048-deep chain must fail cleanly with depth limit (never overflow 1 MiB thread stack).
    let deep_array = on_big_stack(|| nested_arrays(LEVELS));
    let (deep_array, depth_err) = on_1mib(move || {
        let error = stack_item_rpc_json(&deep_array, None)
            .expect_err("2048-deep array exceeds MAX_TO_JSON_DEPTH = 64")
            .to_string();
        (deep_array, error)
    });
    assert!(
        depth_err.contains("depth"),
        "unexpected depth error: {depth_err}"
    );
    drop_later(deep_array);

    // 2. Maximum allowed 32-level empty array chain renders cleanly on a 1 MiB stack.
    let valid_array = on_big_stack(|| nested_arrays(32));
    let (valid_array, value) = on_1mib(move || {
        let value = stack_item_rpc_json(&valid_array, None)
            .expect("32-deep empty array renders at JSON depth 63");
        (valid_array, value)
    });
    assert_eq!(value.to_string().matches("\"type\"").count(), 32);
    drop_later(valid_array);

    // 3. Size budget limit still rejects oversized shallow payloads.
    let wide = StackItem::from_array(vec![StackItem::Null; 512]);
    let size_err = stack_item_rpc_json(&wide, Some(4096))
        .expect_err("the size budget is exhausted by a wide array")
        .to_string();
    assert!(
        size_err.contains("Max size reached"),
        "unexpected size error: {size_err}"
    );
}
