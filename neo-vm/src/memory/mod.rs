// Copyright (c) 2024 Neo-RS Project
// This file is part of the neo-rs project
// Licensed under the MIT License
// See LICENSE file for details

//! Memory management for the Neo Virtual Machine.
//!
//! ## Stack Allocator
//!
//! [`StackAllocator`] recycles the cleared backing buffers of unloaded evaluation
//! stacks, within explicit bounds on buffer count, capacity and bytes.

pub mod stack_allocator;

pub use stack_allocator::{
    StackAllocator, StackAllocatorLimits, StackAllocatorStats, StackBufferRejection,
};
