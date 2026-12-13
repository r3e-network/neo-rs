#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::interpreter) enum TryState {
    Try,
    Catch,
    Finally,
}

#[derive(Debug, Clone)]
pub(in crate::interpreter) struct TryFrame {
    pub(in crate::interpreter) catch_ip: Option<isize>,
    pub(in crate::interpreter) finally_ip: Option<isize>,
    pub(in crate::interpreter) call_depth: usize,
    pub(in crate::interpreter) state: TryState,
    pub(in crate::interpreter) end_ip: Option<isize>,
}
