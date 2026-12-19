// Copyright (c) 2024 Neo-RS Project
// This file is part of the neo-rs project
// Licensed under the MIT License
// See LICENSE file for details

//! Memory management modules for the Neo Virtual Machine.
//!
//! This module provides high-performance memory allocation strategies for VM execution,
//! focusing on reducing GC pressure and malloc/free overhead for short-lived objects.
//!
//! ## Pooled Containers
//!
//! Reusable containers (`PooledVec`, `PooledHashMap`) prevent reallocations during
//! typical transaction processing by maintaining fixed capacity buffers.
//!
//! ## Stack Allocator
//!
//! `StackAllocator` recycles the cleared backing buffers of unloaded evaluation
//! stacks, within explicit bounds on buffer count, capacity and bytes.

pub mod pooled_containers;
pub mod stack_allocator;

pub use pooled_containers::{PooledHashMap, PooledVec};
pub use stack_allocator::{
    StackAllocator, StackAllocatorLimits, StackAllocatorStats, StackBufferRejection,
};
