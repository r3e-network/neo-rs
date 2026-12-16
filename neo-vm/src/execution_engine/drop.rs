//
// drop.rs - Drop implementation for ExecutionEngine
//

use super::ExecutionEngine;

impl Drop for ExecutionEngine {
    fn drop(&mut self) {
        // Clear host references to avoid dangling pointers
        self.interop_host = None;
        // Clear all engine-owned item roots before breaking unreachable cycles.
        self.invocation_stack.clear();
        self.result_stack.clear();
        self.uncaught_exception = None;
        self.reference_counter.break_unreachable_cycles();
    }
}
