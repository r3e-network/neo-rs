//! Explicit-stack conversions between tree-shaped values.
//!
//! Converting a tree by recursion costs one native frame per nesting level.
//! The walk here keeps its own work stack instead, so its depth is bounded by
//! the item budget rather than the native stack. Every conversion between
//! stack items and runtime values is a [`TreeWalk`] that runs on it.

use alloc::vec::Vec;

/// The compound types a conversion walks into.
#[derive(Clone, Copy)]
pub(crate) enum Compound {
    Array,
    Struct,
    /// Its children arrive as key, value, key, value, ...
    Map,
}

/// What one value of a tree walk turns into.
pub(crate) enum Step<T, U, K> {
    /// A value without children, already converted.
    Leaf(U),
    /// A compound of kind `K` whose children are to be converted next.
    Compound(K, Vec<T>),
}

/// One conversion of a tree: `T` is the value it reads, `U` the value it builds
/// and `K` what it remembers of an open compound until its children are built.
pub(crate) trait TreeWalk<T, U, K> {
    /// The fault of an `enter` that rejects a value.
    type Error;

    /// Converts a value without children, or names the compound it is and
    /// lists its children in order.
    fn enter(&mut self, value: T) -> Result<Step<T, U, K>, Self::Error>;

    /// Builds the compound `kind` from its converted `children`.
    fn close(&mut self, kind: K, children: Vec<U>) -> U;
}

/// One compound of a walk: its kind, the children still to convert and the
/// children converted so far.
struct Frame<T, U, K> {
    kind: K,
    source: alloc::vec::IntoIter<T>,
    items: Vec<U>,
}

/// Converts the tree `root` depth first, visiting the children of a compound
/// in the order `enter` listed them.
pub(crate) fn convert_tree<T, U, K, W: TreeWalk<T, U, K>>(
    root: T,
    walk: &mut W,
) -> Result<U, W::Error> {
    convert_tree_bounded(root, walk, None, || unreachable!("unbounded depth"))
}

pub(crate) fn convert_tree_with_max_depth<T, U, K, W: TreeWalk<T, U, K>>(
    root: T,
    walk: &mut W,
    max_depth: usize,
    on_depth_exceeded: impl FnOnce() -> W::Error,
) -> Result<U, W::Error> {
    convert_tree_bounded(root, walk, Some(max_depth), on_depth_exceeded)
}

fn convert_tree_bounded<T, U, K, W: TreeWalk<T, U, K>>(
    root: T,
    walk: &mut W,
    max_depth: Option<usize>,
    on_depth_exceeded: impl FnOnce() -> W::Error,
) -> Result<U, W::Error> {
    let mut frames: Vec<Frame<T, U, K>> = Vec::new();
    let mut pending = Some(root);
    // Set once a value is converted and not yet attached to its parent.
    let mut converted: Option<U> = None;
    loop {
        let item = match pending.take() {
            Some(value) => match walk.enter(value)? {
                Step::Leaf(item) => item,
                Step::Compound(kind, children) => {
                    if let Some(limit) = max_depth
                        && frames.len().saturating_add(1) > limit
                    {
                        return Err(on_depth_exceeded());
                    }
                    let mut frame = Frame {
                        kind,
                        items: Vec::with_capacity(children.len()),
                        source: children.into_iter(),
                    };
                    pending = frame.source.next();
                    if pending.is_some() {
                        frames.push(frame);
                        continue;
                    }
                    walk.close(frame.kind, frame.items)
                }
            },
            None => converted.take().expect("a converted value"),
        };

        let Some(frame) = frames.last_mut() else {
            return Ok(item);
        };
        frame.items.push(item);
        pending = frame.source.next();
        if pending.is_none() {
            let frame = frames.pop().expect("open frame");
            converted = Some(walk.close(frame.kind, frame.items));
        }
    }
}

/// [`convert_tree`] for a walk whose `enter` cannot fail.
pub(crate) fn rebuild_tree<T, U, K>(
    root: T,
    walk: &mut impl TreeWalk<T, U, K, Error = std::convert::Infallible>,
) -> U {
    convert_tree(root, walk).unwrap()
}

/// Splits the key, value, ... children of a map into its entries.
pub(crate) fn map_entries<T>(items: Vec<T>) -> Vec<(T, T)> {
    let mut items = items.into_iter();
    let mut entries = Vec::with_capacity(items.len() / 2);
    while let (Some(key), Some(value)) = (items.next(), items.next()) {
        entries.push((key, value));
    }
    entries
}
