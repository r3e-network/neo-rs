use super::super::runtime_types::NESTING_DEPTH_ERROR;
use super::super::state::{PendingException, TryFrame, TryStack, TryState};
use alloc::{
    format,
    string::{String, ToString},
};

pub(super) enum Dispatch {
    Fallthrough,
    Continue,
}

pub(super) fn enter_try_short(
    script: &[u8],
    ip: usize,
    call_depth: usize,
    try_frames: &mut TryStack,
) -> Result<usize, String> {
    if ip + 3 > script.len() {
        return Err("truncated TRY operand".to_string());
    }
    let catch_offset = i32::from(script[ip + 1] as i8);
    let finally_offset = i32::from(script[ip + 2] as i8);
    push_try_frame(
        script.len(),
        ip,
        3,
        catch_offset,
        finally_offset,
        call_depth,
        try_frames,
        "TRY",
    )
}

pub(super) fn enter_try_long(
    script: &[u8],
    ip: usize,
    call_depth: usize,
    try_frames: &mut TryStack,
) -> Result<usize, String> {
    if ip + 9 > script.len() {
        return Err("truncated TRY_L operand".to_string());
    }
    let catch_offset = read_i32_le(script, ip + 1);
    let finally_offset = read_i32_le(script, ip + 5);
    push_try_frame(
        script.len(),
        ip,
        9,
        catch_offset,
        finally_offset,
        call_depth,
        try_frames,
        "TRY_L",
    )
}

pub(super) fn end_try_short(
    script: &[u8],
    ip: usize,
    call_depth: usize,
    try_frames: &mut TryStack,
) -> Result<usize, String> {
    if ip + 2 > script.len() {
        return Err("truncated ENDTRY operand".to_string());
    }
    let offset = i32::from(script[ip + 1] as i8);
    let target_ip = raw_branch_target(ip, offset, "ENDTRY")?;
    end_try_at(script.len(), target_ip, call_depth, try_frames)
}

pub(super) fn end_try_long(
    script: &[u8],
    ip: usize,
    call_depth: usize,
    try_frames: &mut TryStack,
) -> Result<usize, String> {
    if ip + 5 > script.len() {
        return Err("truncated ENDTRY_L operand".to_string());
    }
    let offset = read_i32_le(script, ip + 1);
    let target_ip = raw_branch_target(ip, offset, "ENDTRY_L")?;
    end_try_at(script.len(), target_ip, call_depth, try_frames)
}

pub(super) fn end_finally(
    script_len: usize,
    ip: usize,
    call_depth: usize,
    try_frames: &mut TryStack,
    pending_error: &Option<PendingException>,
    unwinding: &mut bool,
) -> Result<usize, String> {
    let valid_finally = try_frames
        .last_mut()
        .is_some_and(|frame| frame.call_depth == call_depth);
    if !valid_finally {
        return Err("ENDFINALLY without matching finally context".to_string());
    }

    let frame = try_frames.pop().expect("frame checked above");
    if pending_error.is_some() {
        *unwinding = true;
        return Ok(ip);
    }
    let raw_end = frame
        .end_ip
        .ok_or_else(|| "ENDFINALLY without pending end pointer".to_string())?;
    resolve_branch_target(raw_end, script_len, "ENDFINALLY")
}

pub(super) fn route_host_error(
    error: String,
    host_fatal: bool,
    try_frames: &TryStack,
    pending_error: &mut Option<PendingException>,
    unwinding: &mut bool,
) -> Result<(), String> {
    if host_fatal || try_frames.is_empty() || error == NESTING_DEPTH_ERROR {
        return Err(error);
    }
    *pending_error = Some(PendingException::message(error));
    *unwinding = true;
    Ok(())
}

fn read_i32_le(script: &[u8], at: usize) -> i32 {
    i32::from_le_bytes([script[at], script[at + 1], script[at + 2], script[at + 3]])
}

fn optional_branch_target(ip: usize, offset: i32, mnemonic: &str) -> Result<Option<isize>, String> {
    if offset == 0 {
        return Ok(None);
    }
    let target = raw_branch_target(ip, offset, mnemonic)?;
    if target < 0 {
        return Ok(None);
    }
    Ok(Some(target))
}

fn raw_branch_target(ip: usize, offset: i32, mnemonic: &str) -> Result<isize, String> {
    isize::try_from(ip)
        .ok()
        .and_then(|base| base.checked_add(offset as isize))
        .ok_or_else(|| format!("{mnemonic} target out of bounds"))
}

pub(super) fn resolve_branch_target(
    target: isize,
    script_len: usize,
    mnemonic: &str,
) -> Result<usize, String> {
    usize::try_from(target)
        .ok()
        .filter(|&pos| pos <= script_len)
        .ok_or_else(|| format!("{mnemonic} target out of bounds"))
}

fn push_try_frame(
    _script_len: usize,
    ip: usize,
    operand_len: usize,
    catch_offset: i32,
    finally_offset: i32,
    call_depth: usize,
    try_frames: &mut TryStack,
    mnemonic: &str,
) -> Result<usize, String> {
    if catch_offset == 0 && finally_offset == 0 {
        return Err(format!(
            "Both catch and finally offsets cannot be 0 in {mnemonic}"
        ));
    }
    let catch_ip = optional_branch_target(ip, catch_offset, mnemonic)?;
    let finally_ip = optional_branch_target(ip, finally_offset, mnemonic)?;
    try_frames.push(TryFrame {
        catch_ip,
        finally_ip,
        call_depth,
        state: TryState::Try,
        end_ip: None,
    })?;
    Ok(ip + operand_len)
}

fn end_try_at(
    script_len: usize,
    raw_target_ip: isize,
    call_depth: usize,
    try_frames: &mut TryStack,
) -> Result<usize, String> {
    let Some(frame) = try_frames.last_mut() else {
        return Err("No try context".to_string());
    };
    if frame.call_depth != call_depth {
        return Err("ENDTRY cannot exit an outer call's try context".to_string());
    }
    if frame.state == TryState::Finally {
        return Err("The opcode ENDTRY can't be executed in a FINALLY block".to_string());
    }
    if let Some(raw_finally_ip) = frame.finally_ip {
        let finally_ip = resolve_branch_target(raw_finally_ip, script_len, "ENDTRY")?;
        frame.end_ip = Some(raw_target_ip);
        frame.state = TryState::Finally;
        return Ok(finally_ip);
    }
    let target_ip = resolve_branch_target(raw_target_ip, script_len, "ENDTRY")?;
    try_frames.pop();
    Ok(target_ip)
}
