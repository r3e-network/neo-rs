use super::super::runtime_types::NESTING_DEPTH_ERROR;
use super::super::state::{PendingException, TryFrame, TryStack};
use alloc::string::{String, ToString};

pub(super) enum Dispatch {
    Fallthrough,
    Continue,
}

pub(super) fn enter_try_short(
    script: &[u8],
    ip: usize,
    call_depth: usize,
    try_frames: &mut TryStack,
    pending_error: &mut Option<PendingException>,
) -> Result<usize, String> {
    if ip + 3 > script.len() {
        return Ok(raise_fault(ip, "truncated TRY operand", pending_error));
    }
    let catch_offset = i32::from(script[ip + 1] as i8);
    let finally_offset = i32::from(script[ip + 2] as i8);
    push_try_frame(
        script,
        ip,
        3,
        catch_offset,
        finally_offset,
        call_depth,
        try_frames,
        pending_error,
        "TRY",
    )
}

pub(super) fn enter_try_long(
    script: &[u8],
    ip: usize,
    call_depth: usize,
    try_frames: &mut TryStack,
    pending_error: &mut Option<PendingException>,
) -> Result<usize, String> {
    if ip + 9 > script.len() {
        return Ok(raise_fault(ip, "truncated TRY_L operand", pending_error));
    }
    let catch_offset = read_i32_le(script, ip + 1);
    let finally_offset = read_i32_le(script, ip + 5);
    push_try_frame(
        script,
        ip,
        9,
        catch_offset,
        finally_offset,
        call_depth,
        try_frames,
        pending_error,
        "TRY_L",
    )
}

pub(super) fn end_try_short(
    script: &[u8],
    ip: usize,
    try_frames: &mut TryStack,
    pending_error: &mut Option<PendingException>,
) -> usize {
    if ip + 2 > script.len() {
        return raise_fault(ip, "truncated ENDTRY operand", pending_error);
    }
    let offset = i32::from(script[ip + 1] as i8);
    end_try_at(end_target(ip, offset, 2), try_frames)
}

pub(super) fn end_try_long(
    script: &[u8],
    ip: usize,
    try_frames: &mut TryStack,
    pending_error: &mut Option<PendingException>,
) -> usize {
    if ip + 5 > script.len() {
        return raise_fault(ip, "truncated ENDTRY_L operand", pending_error);
    }
    let offset = read_i32_le(script, ip + 1);
    end_try_at(end_target(ip, offset, 5), try_frames)
}

pub(super) fn end_finally(
    ip: usize,
    try_frames: &mut TryStack,
    pending_error: &Option<PendingException>,
) -> Result<Option<usize>, String> {
    let in_finally = try_frames.last_mut().is_some_and(|frame| frame.in_finally);
    if !in_finally {
        return Err("ENDFINALLY without matching finally context".to_string());
    }

    let frame = try_frames.pop().expect("frame checked above");
    if pending_error.is_some() {
        return Ok(Some(ip));
    }
    if frame.end_ip != 0 {
        return Ok(Some(frame.end_ip));
    }
    Ok(None)
}

/// Routes the error of a host call: it propagates when no TRY frame can catch
/// it, and a nesting error always propagates; otherwise it becomes the pending
/// exception.
pub(super) fn route_host_error(
    error: String,
    try_frames: &TryStack,
    pending_error: &mut Option<PendingException>,
) -> Result<(), String> {
    if try_frames.is_empty() || error == NESTING_DEPTH_ERROR {
        return Err(error);
    }
    *pending_error = Some(PendingException::message(error));
    Ok(())
}

/// Records a decode fault and leaves the instruction pointer unchanged.
fn raise_fault(ip: usize, message: &str, pending_error: &mut Option<PendingException>) -> usize {
    *pending_error = Some(PendingException::message(message.to_string()));
    ip
}

fn read_i32_le(script: &[u8], at: usize) -> i32 {
    i32::from_le_bytes([script[at], script[at + 1], script[at + 2], script[at + 3]])
}

/// Resolves a jump-table offset relative to `ip`; a zero offset means "absent".
fn branch_target(ip: usize, offset: i32) -> usize {
    if offset != 0 {
        (ip as isize + offset as isize) as usize
    } else {
        0
    }
}

/// ENDTRY target: the branch offset when non-zero, otherwise the next instruction.
fn end_target(ip: usize, offset: i32, operand_len: usize) -> usize {
    if offset != 0 {
        branch_target(ip, offset)
    } else {
        ip + operand_len
    }
}

fn push_try_frame(
    script: &[u8],
    ip: usize,
    operand_len: usize,
    catch_offset: i32,
    finally_offset: i32,
    call_depth: usize,
    try_frames: &mut TryStack,
    pending_error: &mut Option<PendingException>,
    mnemonic: &str,
) -> Result<usize, String> {
    let catch_ip = branch_target(ip, catch_offset);
    let finally_ip = branch_target(ip, finally_offset);
    if catch_ip > script.len() || finally_ip > script.len() {
        return Ok(raise_fault(
            ip,
            &format!("{mnemonic} target out of bounds"),
            pending_error,
        ));
    }
    try_frames.push(TryFrame {
        catch_ip,
        finally_ip,
        call_depth,
        caught: false,
        in_finally: false,
        end_ip: 0,
    })?;
    Ok(ip + operand_len)
}

fn end_try_at(target_ip: usize, try_frames: &mut TryStack) -> usize {
    if let Some(frame) = try_frames.last_mut()
        && frame.finally_ip != 0
        && !frame.in_finally
    {
        frame.end_ip = target_ip;
        frame.in_finally = true;
        return frame.finally_ip;
    }
    try_frames.pop();
    target_ip
}
