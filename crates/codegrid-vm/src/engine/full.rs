use std::collections::VecDeque;

use codegrid_ir::{Board, BoardId, CodeGridId, ScopedProgram, VerifiedProgram};
use codegrid_model::{
    AttachmentInstruction, Direction, InstructionStackItem, PageDirection, PointerDirection,
    PrimaryInstruction, ShiftDirection, Slot, Value,
};
use num_bigint::BigInt;

use crate::effects::{
    resolve_shared_conflicts, CallerStackRead, CallerStackWrite, CodeWrite, InputRead, MemoryWrite,
    OutputWrite, RegisterWrite,
};
use crate::thread::{CallFrame, ExecutionPhase, ThreadState};
use crate::{
    custom_invocation_seed, effective_address, internal_thread_state, move_folded, move_normal,
    Coordinate, ExecutionScope, FoldStep, InstructionKind, Memory, MemoryLocationId, MemorySpaceId,
    MetricCounterOverflow, RuntimeError, RuntimeErrorKind, StaticCellId, VmConfig, VmFault,
};

use super::{
    commit_effects, committed_code_change_events, committed_state_events, record_cell_visit,
    record_operation, runtime_board, runtime_cell, stack_usage_with_growth, ExecutionMode,
    ExecutionWorkBudget, StackUsage, StepDraft,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Flow {
    Move,
    Stay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CustomOutcome {
    Returned,
    Halted,
    Failed,
    WorkLimit,
}

fn repeat_total(
    attachment: Option<AttachmentInstruction>,
    thread: &ThreadState,
    registers: &[Value; 10],
) -> Option<u8> {
    match attachment {
        Some(AttachmentInstruction::Repeat(total)) => Some(total),
        Some(AttachmentInstruction::RepeatRegister) => {
            Some(registers[usize::from(thread.register_pointer)])
        }
        _ => None,
    }
}

fn repeat_attachment_matches_total(attachment: Option<AttachmentInstruction>, total: u8) -> bool {
    match attachment {
        Some(AttachmentInstruction::Repeat(configured)) => configured == total,
        Some(AttachmentInstruction::RepeatRegister) => total >= 2,
        _ => false,
    }
}

/// The complete semantic state of one synchronous Custom invocation. Metrics
/// and staged observations are deliberately excluded: neither affects future
/// execution, and both are discarded if a work ceiling interrupts the step.
#[derive(Clone, Debug, Eq, PartialEq)]
struct CustomCycleState {
    registers: [Value; 10],
    memory: Memory,
    input: VecDeque<Value>,
    runtime: ScopedProgram,
    threads: Vec<ThreadState>,
    caller_stack: Vec<Value>,
}

impl CustomCycleState {
    fn capture(
        registers: &[Value; 10],
        memory: &Memory,
        input: &VecDeque<Value>,
        runtime: &ScopedProgram,
        threads: &[ThreadState],
        caller_stack: &[Value],
    ) -> Self {
        Self {
            registers: *registers,
            memory: memory.clone(),
            input: input.clone(),
            runtime: runtime.clone(),
            threads: threads.to_vec(),
            caller_stack: caller_stack.to_vec(),
        }
    }

    fn matches(
        &self,
        registers: &[Value; 10],
        memory: &Memory,
        input: &VecDeque<Value>,
        runtime: &ScopedProgram,
        threads: &[ThreadState],
        caller_stack: &[Value],
    ) -> bool {
        self.registers == *registers
            && self.memory == *memory
            && self.input == *input
            && self.runtime == *runtime
            && self.threads == threads
            && self.caller_stack == caller_stack
    }
}

/// Brent cycle detection keeps one checkpoint regardless of the number of
/// Custom dispatches. A repeated complete state proves this invocation can
/// never return, while preserving exact finite-run accounting and telemetry.
struct CustomCycleDetector {
    checkpoint: CustomCycleState,
    power: u64,
    length: u64,
}

impl CustomCycleDetector {
    fn new(checkpoint: CustomCycleState) -> Self {
        Self {
            checkpoint,
            power: 1,
            length: 0,
        }
    }

    fn observe(
        &mut self,
        registers: &[Value; 10],
        memory: &Memory,
        input: &VecDeque<Value>,
        runtime: &ScopedProgram,
        threads: &[ThreadState],
        caller_stack: &[Value],
    ) -> bool {
        self.length = self.length.saturating_add(1);
        if self
            .checkpoint
            .matches(registers, memory, input, runtime, threads, caller_stack)
        {
            return true;
        }
        if self.length == self.power {
            self.checkpoint =
                CustomCycleState::capture(registers, memory, input, runtime, threads, caller_stack);
            self.power = self.power.saturating_mul(2);
            self.length = 0;
        }
        false
    }
}

fn accumulate_custom_stack_usage(
    draft: &mut StepDraft,
    internal_step: u64,
    usage: StackUsage,
) -> Result<(), VmFault> {
    draft.custom_stack_samples.add_usage(internal_step, usage)
}

fn record_custom_caller_stack_sample(
    draft: &mut StepDraft,
    internal_step: u64,
    caller_thread_id: u64,
    stack_before: &[Value],
    staged_pushes: usize,
) -> Result<(), VmFault> {
    if staged_pushes == 0 {
        return Ok(());
    }
    let base = u64::try_from(stack_before.len())
        .map_err(|_| VmFault::MetricCounterOverflow(MetricCounterOverflow::DataStackUsage))?;
    let pushes = u64::try_from(staged_pushes)
        .map_err(|_| VmFault::MetricCounterOverflow(MetricCounterOverflow::DataStackUsage))?;
    let sampled_depth = base
        .checked_add(pushes)
        .ok_or(VmFault::MetricCounterOverflow(
            MetricCounterOverflow::DataStackUsage,
        ))?;
    draft
        .custom_stack_samples
        .add_caller_depth(internal_step, caller_thread_id, sampled_depth);
    Ok(())
}

pub(super) fn evaluate_thread(
    thread: &mut ThreadState,
    step: u64,
    registers: &[Value; 10],
    memory: &Memory,
    input: &VecDeque<Value>,
    caller_stack: Option<&[Value]>,
    runtime: &ScopedProgram,
    verified_program: &VerifiedProgram,
    config: VmConfig,
    metrics: &mut crate::RuntimeMetrics,
    draft: &mut StepDraft,
    mode: ExecutionMode,
    budget: &mut ExecutionWorkBudget,
) {
    if thread.phase == ExecutionPhase::Terminated {
        if mode.scope == ExecutionScope::Outer {
            draft.fault = Some(VmFault::InternalInvariantViolation);
        }
        return;
    }
    match budget.consume(mode.scope) {
        Ok(true) => {}
        Ok(false) => {
            draft.work_limit_exceeded = true;
            return;
        }
        Err(overflow) => {
            draft.fault = Some(VmFault::MetricCounterOverflow(overflow));
            return;
        }
    }

    let active_registers = thread.private_registers.unwrap_or(*registers);
    let registers = &active_registers;
    if thread.private_registers.is_some() {
        draft.effects.private_register_threads.insert(thread.id);
    }

    match thread.phase {
        ExecutionPhase::Normal => execute_normal(
            thread,
            step,
            registers,
            memory,
            input,
            caller_stack,
            runtime,
            verified_program,
            config,
            metrics,
            draft,
            mode,
            budget,
        ),
        ExecutionPhase::AfterCall => {
            execute_after_call(thread, step, runtime, config, metrics, draft, mode)
        }
        ExecutionPhase::Repeat { total, completed } => execute_repeat(
            thread,
            step,
            registers,
            memory,
            input,
            caller_stack,
            runtime,
            verified_program,
            config,
            metrics,
            draft,
            mode,
            total,
            completed,
            budget,
        ),
        ExecutionPhase::Fold {
            fold_id,
            internal_position,
            internal_direction,
            saved_outer_direction,
            outer_repeat,
        } => execute_fold_cell(
            thread,
            step,
            registers,
            memory,
            input,
            caller_stack,
            runtime,
            verified_program,
            config,
            metrics,
            draft,
            mode,
            fold_id,
            internal_position,
            internal_direction,
            saved_outer_direction,
            None,
            outer_repeat,
            budget,
        ),
        ExecutionPhase::FoldRepeat {
            fold_id,
            internal_position,
            internal_direction,
            saved_outer_direction,
            total,
            completed,
            outer_repeat,
        } => execute_fold_cell(
            thread,
            step,
            registers,
            memory,
            input,
            caller_stack,
            runtime,
            verified_program,
            config,
            metrics,
            draft,
            mode,
            fold_id,
            internal_position,
            internal_direction,
            saved_outer_direction,
            Some((total, completed)),
            outer_repeat,
            budget,
        ),
        ExecutionPhase::FoldResume {
            saved_outer_direction,
            outer_repeat,
        } => execute_fold_resume(
            thread,
            step,
            registers,
            memory,
            input,
            caller_stack,
            runtime,
            verified_program,
            config,
            metrics,
            draft,
            mode,
            saved_outer_direction,
            outer_repeat,
            budget,
        ),
        ExecutionPhase::Terminated => unreachable!("terminated threads are skipped"),
    }
}

fn execute_normal(
    thread: &mut ThreadState,
    step: u64,
    registers: &[Value; 10],
    memory: &Memory,
    input: &VecDeque<Value>,
    caller_stack: Option<&[Value]>,
    runtime: &ScopedProgram,
    program: &VerifiedProgram,
    config: VmConfig,
    metrics: &mut crate::RuntimeMetrics,
    draft: &mut StepDraft,
    mode: ExecutionMode,
    budget: &mut ExecutionWorkBudget,
) {
    let Some(cell) = runtime_cell(runtime, thread.board, thread.position).cloned() else {
        draft.fault = Some(VmFault::InternalInvariantViolation);
        return;
    };
    let id = cell_id(mode.code_grid, thread.board, None, thread.position);
    record_cell_visit(metrics, draft, thread, id, mode.scope);
    // Keep this before resolving Primary or Attachment operands.
    if !condition_matches(cell.prefix, thread, registers, metrics, draft, mode, id) {
        move_normal_cell(thread, step, runtime, config, draft, mode);
        return;
    }
    let Some(primary) = cell.primary else {
        if let Some(
            attachment @ (AttachmentInstruction::ReadCode | AttachmentInstruction::WriteCode),
        ) = cell.attachment
        {
            execute_attachment(thread, attachment, id, None, metrics, draft);
            if draft.fault.is_some() {
                return;
            }
        } else if cell
            .attachment
            .is_some_and(AttachmentInstruction::is_repeat)
        {
            // A previous WriteCode may have cleared this cell. Repeat has no
            // Primary to execute, so it is skipped with the empty cell.
        } else if cell.attachment.is_some() {
            draft.fault = Some(VmFault::InternalInvariantViolation);
            return;
        }
        move_normal_cell(thread, step, runtime, config, draft, mode);
        return;
    };

    let total = repeat_total(cell.attachment, thread, registers);
    if total == Some(0) {
        move_normal_cell(thread, step, runtime, config, draft, mode);
        return;
    }

    record_primary(primary, metrics, draft);
    if draft.fault.is_some() {
        return;
    }
    let flow = execute_primary(
        thread,
        primary,
        step,
        registers,
        memory,
        input,
        caller_stack,
        runtime,
        program,
        config,
        metrics,
        draft,
        mode,
        total.filter(|total| *total > 1).map(|total| (total, 1)),
        budget,
    );
    if draft.fault.is_some() || flow != Flow::Move {
        return;
    }

    if let Some(total) = total.filter(|total| *total > 1) {
        thread.phase = ExecutionPhase::Repeat {
            total,
            completed: 1,
        };
        return;
    }
    if let Some(attachment) = cell.attachment.filter(|attachment| !attachment.is_repeat()) {
        execute_attachment(thread, attachment, id, cell.primary, metrics, draft);
        if draft.fault.is_some() {
            return;
        }
    }
    move_current(thread, step, runtime, config, draft, mode);
}

fn execute_repeat(
    thread: &mut ThreadState,
    step: u64,
    registers: &[Value; 10],
    memory: &Memory,
    input: &VecDeque<Value>,
    caller_stack: Option<&[Value]>,
    runtime: &ScopedProgram,
    program: &VerifiedProgram,
    config: VmConfig,
    metrics: &mut crate::RuntimeMetrics,
    draft: &mut StepDraft,
    mode: ExecutionMode,
    total: u8,
    completed: u8,
    budget: &mut ExecutionWorkBudget,
) {
    let Some(cell) = runtime_cell(runtime, thread.board, thread.position).cloned() else {
        draft.fault = Some(VmFault::InternalInvariantViolation);
        return;
    };
    if !repeat_attachment_matches_total(cell.attachment, total) || completed >= total {
        draft.fault = Some(VmFault::InternalInvariantViolation);
        return;
    }
    let id = cell_id(mode.code_grid, thread.board, None, thread.position);
    record_cell_visit(metrics, draft, thread, id, mode.scope);
    if !condition_matches(cell.prefix, thread, registers, metrics, draft, mode, id) {
        thread.phase = ExecutionPhase::Normal;
        move_normal_cell(thread, step, runtime, config, draft, mode);
        return;
    }
    let Some(primary) = cell.primary else {
        thread.phase = ExecutionPhase::Normal;
        move_normal_cell(thread, step, runtime, config, draft, mode);
        return;
    };
    record_primary(primary, metrics, draft);
    if draft.fault.is_some() {
        return;
    }
    let flow = execute_primary(
        thread,
        primary,
        step,
        registers,
        memory,
        input,
        caller_stack,
        runtime,
        program,
        config,
        metrics,
        draft,
        mode,
        Some((total, completed + 1)),
        budget,
    );
    if draft.fault.is_some() || flow != Flow::Move {
        return;
    }
    let completed = completed + 1;
    if completed == total {
        thread.phase = ExecutionPhase::Normal;
        move_current(thread, step, runtime, config, draft, mode);
    } else {
        thread.phase = ExecutionPhase::Repeat { total, completed };
    }
}

fn execute_after_call(
    thread: &mut ThreadState,
    step: u64,
    runtime: &ScopedProgram,
    config: VmConfig,
    metrics: &mut crate::RuntimeMetrics,
    draft: &mut StepDraft,
    mode: ExecutionMode,
) {
    let Some(cell) = runtime_cell(runtime, thread.board, thread.position).cloned() else {
        draft.fault = Some(VmFault::InternalInvariantViolation);
        return;
    };
    if let Some(attachment @ (AttachmentInstruction::ReadCode | AttachmentInstruction::WriteCode)) =
        cell.attachment
    {
        execute_attachment(
            thread,
            attachment,
            cell_id(mode.code_grid, thread.board, None, thread.position),
            cell.primary,
            metrics,
            draft,
        );
    }
    if draft.fault.is_some() {
        return;
    }
    thread.phase = ExecutionPhase::Normal;
    move_normal_cell(thread, step, runtime, config, draft, mode);
}

fn execute_fold_resume(
    thread: &mut ThreadState,
    step: u64,
    registers: &[Value; 10],
    memory: &Memory,
    input: &VecDeque<Value>,
    caller_stack: Option<&[Value]>,
    runtime: &ScopedProgram,
    program: &VerifiedProgram,
    config: VmConfig,
    metrics: &mut crate::RuntimeMetrics,
    draft: &mut StepDraft,
    mode: ExecutionMode,
    saved_outer_direction: Direction,
    outer_repeat: Option<(u8, u8)>,
    budget: &mut ExecutionWorkBudget,
) {
    thread.direction = saved_outer_direction;
    if let Some((total, completed)) = outer_repeat {
        if total == 0 || completed == 0 || completed > total {
            draft.fault = Some(VmFault::InternalInvariantViolation);
            return;
        }
        if completed < total {
            execute_repeat(
                thread,
                step,
                registers,
                memory,
                input,
                caller_stack,
                runtime,
                program,
                config,
                metrics,
                draft,
                mode,
                total,
                completed,
                budget,
            );
            return;
        }
    }

    let Some(cell) = runtime_cell(runtime, thread.board, thread.position).cloned() else {
        draft.fault = Some(VmFault::InternalInvariantViolation);
        return;
    };
    if let Some(attachment @ (AttachmentInstruction::ReadCode | AttachmentInstruction::WriteCode)) =
        cell.attachment
    {
        execute_attachment(
            thread,
            attachment,
            cell_id(mode.code_grid, thread.board, None, thread.position),
            cell.primary,
            metrics,
            draft,
        );
    } else if cell
        .attachment
        .is_some_and(|attachment| !attachment.is_repeat())
    {
        draft.fault = Some(VmFault::InternalInvariantViolation);
        return;
    }
    if draft.fault.is_some() {
        return;
    }
    thread.phase = ExecutionPhase::Normal;
    move_normal_cell(thread, step, runtime, config, draft, mode);
}

fn execute_fold_cell(
    thread: &mut ThreadState,
    step: u64,
    registers: &[Value; 10],
    memory: &Memory,
    input: &VecDeque<Value>,
    caller_stack: Option<&[Value]>,
    runtime: &ScopedProgram,
    program: &VerifiedProgram,
    config: VmConfig,
    metrics: &mut crate::RuntimeMetrics,
    draft: &mut StepDraft,
    mode: ExecutionMode,
    fold_id: Slot,
    mut position: Coordinate,
    direction: Direction,
    saved_outer_direction: Direction,
    repetition: Option<(u8, u8)>,
    outer_repeat: Option<(u8, u8)>,
    budget: &mut ExecutionWorkBudget,
) {
    let Some(board) = runtime_board(runtime, thread.board) else {
        draft.fault = Some(VmFault::InternalInvariantViolation);
        return;
    };
    let Some(block) = board.folded_blocks.get(&fold_id) else {
        draft.fault = Some(VmFault::InternalInvariantViolation);
        return;
    };
    if block.cells.get(position.x) == Some(&None) {
        match advance_folded(position, direction, &block.cells) {
            Some(FoldStep::Moved(next)) => {
                position = next;
                thread.phase = ExecutionPhase::Fold {
                    fold_id,
                    internal_position: position,
                    internal_direction: direction,
                    saved_outer_direction,
                    outer_repeat,
                };
            }
            Some(FoldStep::VerticalExit(_)) => {
                thread.direction = saved_outer_direction;
                thread.phase = ExecutionPhase::FoldResume {
                    saved_outer_direction,
                    outer_repeat,
                };
                return;
            }
            None => {
                draft.fault = Some(VmFault::InternalInvariantViolation);
                return;
            }
        }
    }
    let Some(primary) = block.cells.get(position.x).copied() else {
        draft.fault = Some(VmFault::InternalInvariantViolation);
        return;
    };
    let attachment = block.attachments.get(&position.x).copied();
    if let Some((total, completed)) = repetition {
        if !repeat_attachment_matches_total(attachment, total) || completed >= total {
            draft.fault = Some(VmFault::InternalInvariantViolation);
            return;
        }
    }
    thread.direction = direction;
    let cell = cell_id(mode.code_grid, thread.board, Some(fold_id), position);
    record_cell_visit(metrics, draft, thread, cell, mode.scope);
    // Keep this before resolving either instruction's operands.
    let matched = condition_matches(
        block.prefixes.get(&position.x).copied(),
        thread,
        registers,
        metrics,
        draft,
        mode,
        cell,
    );
    let total = repetition.map(|(total, _)| total).or_else(|| {
        matched
            .then(|| repeat_total(attachment, thread, registers))
            .flatten()
    });
    let skip_for_zero_repeat = total == Some(0);
    let flow = if let Some(primary) = primary.filter(|_| matched && !skip_for_zero_repeat) {
        record_primary(primary, metrics, draft);
        if draft.fault.is_some() {
            return;
        }
        execute_primary(
            thread,
            primary,
            step,
            registers,
            memory,
            input,
            caller_stack,
            runtime,
            program,
            config,
            metrics,
            draft,
            mode,
            None,
            budget,
        )
    } else {
        Flow::Move
    };
    if draft.fault.is_some() || flow != Flow::Move {
        return;
    }
    if matched {
        match (attachment, repetition, total) {
            (Some(attachment), None, Some(total))
                if attachment.is_repeat() && total > 1 && primary.is_some() =>
            {
                thread.phase = ExecutionPhase::FoldRepeat {
                    fold_id,
                    internal_position: position,
                    internal_direction: thread.direction,
                    saved_outer_direction,
                    total,
                    completed: 1,
                    outer_repeat,
                };
                return;
            }
            (Some(attachment), Some((total, completed)), Some(total_from_phase))
                if attachment.is_repeat() && total == total_from_phase && primary.is_some() =>
            {
                let completed = completed + 1;
                if completed < total {
                    thread.phase = ExecutionPhase::FoldRepeat {
                        fold_id,
                        internal_position: position,
                        internal_direction: thread.direction,
                        saved_outer_direction,
                        total,
                        completed,
                        outer_repeat,
                    };
                    return;
                }
            }
            (
                Some(
                    attachment @ (AttachmentInstruction::ReadCode
                    | AttachmentInstruction::WriteCode),
                ),
                None,
                _,
            ) => {
                execute_attachment(thread, attachment, cell, primary, metrics, draft);
                if draft.fault.is_some() {
                    return;
                }
            }
            (Some(attachment), Some(_), _) if attachment.is_repeat() => {}
            (_, Some(_), _) => {}
            _ => {}
        }
    }
    thread.phase = ExecutionPhase::Fold {
        fold_id,
        internal_position: position,
        internal_direction: thread.direction,
        saved_outer_direction,
        outer_repeat,
    };
    let next_direction = thread.direction;
    match advance_folded(position, next_direction, &block.cells) {
        Some(FoldStep::Moved(next)) => {
            thread.phase = ExecutionPhase::Fold {
                fold_id,
                internal_position: next,
                internal_direction: next_direction,
                saved_outer_direction,
                outer_repeat,
            };
        }
        Some(FoldStep::VerticalExit(_)) => {
            thread.direction = saved_outer_direction;
            thread.phase = ExecutionPhase::FoldResume {
                saved_outer_direction,
                outer_repeat,
            };
        }
        None => draft.fault = Some(VmFault::InternalInvariantViolation),
    }
}

/// Empty Folded Block cells are layout slots, not instruction dispatches.
fn advance_folded(
    position: Coordinate,
    direction: Direction,
    cells: &[Option<PrimaryInstruction>],
) -> Option<FoldStep> {
    let mut position = position;
    loop {
        match move_folded(position, direction, cells.len())? {
            FoldStep::Moved(next) if cells[next.x].is_none() => position = next,
            movement => return Some(movement),
        }
    }
}

fn execute_primary(
    thread: &mut ThreadState,
    primary: PrimaryInstruction,
    step: u64,
    registers: &[Value; 10],
    memory: &Memory,
    input: &VecDeque<Value>,
    caller_stack: Option<&[Value]>,
    runtime: &ScopedProgram,
    program: &VerifiedProgram,
    config: VmConfig,
    metrics: &mut crate::RuntimeMetrics,
    draft: &mut StepDraft,
    mode: ExecutionMode,
    repetition: Option<(u8, u8)>,
    budget: &mut ExecutionWorkBudget,
) -> Flow {
    let value = registers[usize::from(thread.register_pointer)];
    match primary {
        PrimaryInstruction::Direction(direction) => thread.direction = direction,
        PrimaryInstruction::RandomDirection => thread.direction = thread.rng.next_direction(),
        PrimaryInstruction::Compare => {
            if let Some(a) = thread.data_stack.last().copied() {
                let result = match a.cmp(&value) {
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => 1,
                    std::cmp::Ordering::Less => 2,
                };
                stage_register(thread, result, draft);
            }
        }
        PrimaryInstruction::Read => {
            if mode.scope == ExecutionScope::Outer {
                let value = input.front().copied();
                draft.effects.input_reads.push(InputRead {
                    thread_id: thread.id,
                    register: thread.register_pointer,
                    value,
                });
                thread.status_flag = u8::from(value.is_none());
            } else {
                let value = caller_stack.and_then(|stack| stack.last().copied());
                draft.effects.caller_stack_reads.push(CallerStackRead {
                    thread_id: thread.id,
                    register: thread.register_pointer,
                    value,
                });
                thread.status_flag = u8::from(value.is_none());
            }
        }
        PrimaryInstruction::Clear => {
            stage_register(thread, 0, draft);
        }
        PrimaryInstruction::Add => {
            thread.status_flag = u8::from(value == 255);
            stage_register(thread, value.wrapping_add(1), draft);
        }
        PrimaryInstruction::Sub => {
            thread.status_flag = u8::from(value == 0);
            stage_register(thread, value.wrapping_sub(1), draft);
        }
        PrimaryInstruction::MoveRegisterPointer(direction) => {
            thread.status_flag = u8::from(match direction {
                PointerDirection::Left => thread.register_pointer == 0,
                PointerDirection::Right => thread.register_pointer == 9,
            });
            thread.register_pointer = match direction {
                PointerDirection::Left => (thread.register_pointer + 9) % 10,
                PointerDirection::Right => (thread.register_pointer + 1) % 10,
            };
        }
        PrimaryInstruction::Output | PrimaryInstruction::OutputImmediate(_) => {
            let value = match primary {
                PrimaryInstruction::OutputImmediate(digit) => digit.get(),
                _ => value,
            };
            if mode.scope == ExecutionScope::Outer {
                draft.effects.output_writes.push(OutputWrite {
                    thread_id: thread.id,
                    value,
                });
            } else {
                draft.effects.caller_stack_writes.push(CallerStackWrite {
                    thread_id: thread.id,
                    value,
                });
            }
        }
        PrimaryInstruction::Push => thread.data_stack.push(value),
        PrimaryInstruction::PopAdd => {
            thread.status_flag = 1;
            if let Some(popped) = thread.data_stack.pop() {
                thread.status_flag = u8::from(u16::from(value) + u16::from(popped) > 255);
                stage_register(thread, value.wrapping_add(popped), draft);
            }
        }
        PrimaryInstruction::Decode => {
            if let Some(item) = InstructionStackItem::from_code(value) {
                thread.instruction_stack.push(item);
            }
        }
        PrimaryInstruction::Encode => {
            if let Some(item) = thread.instruction_stack.pop() {
                let code = match item {
                    InstructionStackItem::Empty => 32,
                    InstructionStackItem::Primary(primary) => primary.code(),
                };
                stage_register(thread, code, draft);
            }
        }
        PrimaryInstruction::Call(_) | PrimaryInstruction::CallRegister => {
            let function = match primary {
                PrimaryInstruction::Call(function) => function,
                _ => match Slot::new(value) {
                    Some(function) => function,
                    None => return Flow::Move,
                },
            };
            let current_function = match thread.board {
                BoardId::Function(current) => Some(current),
                BoardId::Main => None,
            };
            let Some(board) = runtime_board(runtime, thread.board) else {
                draft.fault = Some(VmFault::InternalInvariantViolation);
                return Flow::Stay;
            };
            let Some(index) = thread
                .position
                .y
                .checked_mul(board.width)
                .and_then(|base| base.checked_add(thread.position.x))
            else {
                draft.fault = Some(VmFault::InternalInvariantViolation);
                return Flow::Stay;
            };
            let is_tail = matches!(primary, PrimaryInstruction::Call(_))
                && current_function == Some(function)
                && program.is_tail_call(mode.code_grid, function, index);
            let (position, direction) = match runtime.functions.get(&function) {
                Some(target) => match first_entry(target) {
                    Some(entry) => entry,
                    None => {
                        draft.fault = Some(VmFault::InternalInvariantViolation);
                        return Flow::Stay;
                    }
                },
                None if primary == PrimaryInstruction::CallRegister => {
                    (Coordinate { x: 0, y: 0 }, Direction::Right)
                }
                None => {
                    draft.fault = Some(VmFault::InternalInvariantViolation);
                    return Flow::Stay;
                }
            };
            if !is_tail {
                thread.call_stack.push(CallFrame {
                    caller_board: thread.board,
                    call_position: thread.position,
                    saved_direction: thread.direction,
                    saved_registers: thread.private_registers,
                    saved_register_pointer: thread.register_pointer,
                    saved_status_flag: thread.status_flag,
                });
            }
            thread.private_registers = Some(*registers);
            thread.board = BoardId::Function(function);
            thread.position = position;
            thread.direction = direction;
            return Flow::Stay;
        }
        PrimaryInstruction::Return => {
            let Some(frame) = thread.call_stack.pop() else {
                draft.errors.push(RuntimeError::new(
                    step,
                    mode.scope,
                    RuntimeErrorKind::ReturnWithoutCall {
                        thread_id: thread.id,
                        board: thread.board,
                        position: thread.position,
                    },
                ));
                return Flow::Stay;
            };
            thread.private_registers = frame.saved_registers;
            thread.register_pointer = frame.saved_register_pointer;
            thread.status_flag = frame.saved_status_flag;
            thread.board = frame.caller_board;
            thread.position = frame.call_position;
            thread.direction = frame.saved_direction;
            thread.phase = ExecutionPhase::AfterCall;
            return Flow::Stay;
        }
        PrimaryInstruction::Nand => {
            if let Some(popped) = thread.data_stack.pop() {
                stage_register(thread, !(value & popped), draft);
            }
        }
        PrimaryInstruction::MemoryLoad => {
            let address = effective_address(&thread.page, value);
            metrics.record_memory_access(memory_location(mode, step, address.clone()));
            thread.data_stack.push(memory.read(&address));
        }
        PrimaryInstruction::MemoryStore => {
            if let Some(stored) = thread.data_stack.pop() {
                let address = effective_address(&thread.page, value);
                let location = memory_location(mode, step, address);
                metrics.record_memory_access(location.clone());
                draft.effects.memory_writes.push(MemoryWrite {
                    thread_id: thread.id,
                    location,
                    value: stored,
                });
            }
        }
        PrimaryInstruction::MovePage(direction) => match direction {
            PageDirection::Increment => thread.page += BigInt::from(1u8),
            PageDirection::Decrement => thread.page -= BigInt::from(1u8),
        },
        PrimaryInstruction::Shift(direction) => {
            thread.status_flag = match direction {
                ShiftDirection::Left => value >> 7,
                ShiftDirection::Right => value & 1,
            };
            stage_register(
                thread,
                match direction {
                    ShiftDirection::Left => value.wrapping_shl(1),
                    ShiftDirection::Right => value >> 1,
                },
                draft,
            );
        }
        PrimaryInstruction::FoldedBlock(_) | PrimaryInstruction::FoldedBlockRegister => {
            let fold_id = match primary {
                PrimaryInstruction::FoldedBlock(fold_id) => fold_id,
                _ => match Slot::new(value) {
                    Some(fold_id) => fold_id,
                    None => return Flow::Move,
                },
            };
            if !runtime_board(runtime, thread.board)
                .is_some_and(|board| board.folded_blocks.contains_key(&fold_id))
            {
                if primary == PrimaryInstruction::FoldedBlockRegister {
                    thread.phase = ExecutionPhase::FoldResume {
                        saved_outer_direction: thread.direction,
                        outer_repeat: repetition,
                    };
                    return Flow::Stay;
                }
                draft.errors.push(RuntimeError::new(
                    step,
                    mode.scope,
                    RuntimeErrorKind::FoldedBlockWithoutDefinition {
                        thread_id: thread.id,
                        board: thread.board,
                        position: thread.position,
                        fold_id,
                    },
                ));
                return Flow::Stay;
            }
            let outer_repeat = repetition;
            let saved_outer_direction = thread.direction;
            thread.phase = ExecutionPhase::Fold {
                fold_id,
                internal_position: Coordinate { x: 0, y: 0 },
                internal_direction: Direction::Right,
                saved_outer_direction,
                outer_repeat,
            };
            execute_fold_cell(
                thread,
                step,
                registers,
                memory,
                input,
                caller_stack,
                runtime,
                program,
                config,
                metrics,
                draft,
                mode,
                fold_id,
                Coordinate { x: 0, y: 0 },
                Direction::Right,
                saved_outer_direction,
                None,
                outer_repeat,
                budget,
            );
            return Flow::Stay;
        }
        PrimaryInstruction::Custom(custom_id) => {
            match execute_custom(
                thread, custom_id, step, program, config, metrics, draft, budget,
            ) {
                CustomOutcome::Returned => {}
                CustomOutcome::Halted | CustomOutcome::Failed | CustomOutcome::WorkLimit => {
                    return Flow::Stay;
                }
            }
        }
        PrimaryInstruction::CustomReturn => {
            if mode.scope == ExecutionScope::Outer {
                draft.fault = Some(VmFault::InternalInvariantViolation);
            } else {
                thread.phase = ExecutionPhase::Terminated;
            }
            return Flow::Stay;
        }
        PrimaryInstruction::Halt => {
            draft.halt_requested = true;
            return Flow::Stay;
        }
    }
    Flow::Move
}

fn execute_attachment(
    thread: &mut ThreadState,
    attachment: AttachmentInstruction,
    cell: StaticCellId,
    step_start_primary: Option<PrimaryInstruction>,
    metrics: &mut crate::RuntimeMetrics,
    draft: &mut StepDraft,
) {
    let read_item = if attachment == AttachmentInstruction::ReadCode {
        match step_start_primary {
            Some(primary) => match InstructionStackItem::from_primary(primary) {
                Some(item) => Some(item),
                None => return,
            },
            None => Some(InstructionStackItem::Empty),
        }
    } else {
        None
    };
    if attachment == AttachmentInstruction::WriteCode {
        if let (Some(_), Some(item)) = (cell.folded_block, thread.instruction_stack.last()) {
            if item.primary().is_some_and(|primary| {
                !codegrid_ir::folded_primary_allowed(
                    primary,
                    matches!(cell.code_grid, CodeGridId::Outer),
                )
            }) {
                // A forbidden Folded Block write is not an executed
                // WriteCode: retain both the current code and stack item.
                return;
            }
        }
    }
    let Some(kind) = InstructionKind::from_attachment(attachment) else {
        draft.fault = Some(VmFault::InternalInvariantViolation);
        return;
    };
    record_operation(metrics, kind, draft);
    if draft.fault.is_some() {
        return;
    }
    match attachment {
        AttachmentInstruction::ReadCode => {
            let Some(item) = read_item else {
                draft.fault = Some(VmFault::InternalInvariantViolation);
                return;
            };
            thread.instruction_stack.push(item);
        }
        AttachmentInstruction::WriteCode => {
            if let Some(item) = thread.instruction_stack.pop() {
                draft.effects.code_writes.push(CodeWrite {
                    thread_id: thread.id,
                    cell,
                    primary: item.primary(),
                });
            }
        }
        AttachmentInstruction::Repeat(_) | AttachmentInstruction::RepeatRegister => {
            draft.fault = Some(VmFault::InternalInvariantViolation);
        }
    }
}

fn execute_custom(
    caller: &mut ThreadState,
    custom_id: Slot,
    step: u64,
    program: &VerifiedProgram,
    config: VmConfig,
    metrics: &mut crate::RuntimeMetrics,
    outer_draft: &mut StepDraft,
    budget: &mut ExecutionWorkBudget,
) -> CustomOutcome {
    let Some(definition) = program.program().customs.get(&custom_id) else {
        outer_draft.fault = Some(VmFault::InternalInvariantViolation);
        return CustomOutcome::Failed;
    };
    let mut runtime = definition.program.clone();
    let mut registers = [0; 10];
    let mut memory = Memory::default();
    let mut input = VecDeque::new();
    let invocation_seed = custom_invocation_seed(config.seed(), caller.id, step, custom_id);
    let mut threads = initial_custom_threads(&runtime, invocation_seed);
    for internal in &mut threads {
        internal.status_flag = caller.status_flag;
    }
    let mut cycle_detector = budget.is_limited().then(|| {
        CustomCycleDetector::new(CustomCycleState::capture(
            &registers,
            &memory,
            &input,
            &runtime,
            &threads,
            &caller.data_stack,
        ))
    });
    let mut internal_step = 1_u64;
    loop {
        let scope = ExecutionScope::Custom {
            caller_thread_id: caller.id,
            custom_id,
            internal_step,
        };
        let registers_before = registers;
        let memory_before = memory.clone();
        let runtime_before = runtime.clone();
        let threads_before = threads.clone();
        let caller_stack_before = caller.data_stack.clone();
        let mut local_draft = StepDraft {
            collect_observations: outer_draft.collect_observations,
            collect_code_changes: outer_draft.collect_code_changes,
            ..StepDraft::default()
        };
        let mode = ExecutionMode {
            code_grid: CodeGridId::Custom(custom_id),
            scope,
        };
        for thread in &mut threads {
            if thread.phase == ExecutionPhase::Terminated {
                continue;
            }
            evaluate_thread(
                thread,
                step,
                &registers_before,
                &memory_before,
                &input,
                Some(&caller_stack_before),
                &runtime_before,
                program,
                config,
                metrics,
                &mut local_draft,
                mode,
                budget,
            );
            if local_draft.work_limit_exceeded {
                outer_draft.work_limit_exceeded = true;
                return CustomOutcome::WorkLimit;
            }
            if local_draft.fault.is_some() {
                outer_draft.fault = local_draft.fault;
                return CustomOutcome::Failed;
            }
        }
        local_draft.errors.extend(resolve_shared_conflicts(
            &local_draft.effects,
            false,
            !caller_stack_before.is_empty(),
            step,
            scope,
        ));
        if let Err(fault) = record_custom_caller_stack_sample(
            outer_draft,
            internal_step,
            caller.id,
            &caller_stack_before,
            local_draft.effects.caller_stack_writes.len(),
        ) {
            outer_draft.fault = Some(fault);
            return CustomOutcome::Failed;
        }
        if !local_draft.errors.is_empty() {
            let stack_usage = match stack_usage_with_growth(&threads_before, &threads) {
                Ok(usage) => usage,
                Err(fault) => {
                    outer_draft.fault = Some(fault);
                    return CustomOutcome::Failed;
                }
            };
            if let Err(fault) =
                accumulate_custom_stack_usage(outer_draft, internal_step, stack_usage)
            {
                outer_draft.fault = Some(fault);
                return CustomOutcome::Failed;
            }
            outer_draft.errors.extend(local_draft.errors);
            return CustomOutcome::Failed;
        }

        let mut unused_output = Vec::new();
        commit_effects(
            &mut registers,
            &mut threads,
            &mut memory,
            &mut input,
            &mut unused_output,
            &mut runtime,
            &local_draft.effects,
        );
        if local_draft
            .effects
            .caller_stack_reads
            .iter()
            .any(|read| read.value.is_some())
        {
            caller.data_stack.pop();
        }
        caller.data_stack.extend(
            local_draft
                .effects
                .caller_stack_writes
                .iter()
                .map(|write| write.value),
        );

        let stack_usage = match stack_usage_with_growth(&threads_before, &threads) {
            Ok(usage) => usage,
            Err(fault) => {
                outer_draft.fault = Some(fault);
                return CustomOutcome::Failed;
            }
        };
        if let Err(fault) = accumulate_custom_stack_usage(outer_draft, internal_step, stack_usage) {
            outer_draft.fault = Some(fault);
            return CustomOutcome::Failed;
        }
        if outer_draft.collect_observations {
            outer_draft.events.append(local_draft.events);
            outer_draft.committed_events.extend(committed_state_events(
                scope,
                &registers_before,
                &registers,
                &memory_before,
                &memory,
                &runtime_before,
                &runtime,
                &threads_before,
                &threads,
                &local_draft.effects,
            ));
        } else if outer_draft.collect_code_changes {
            outer_draft
                .committed_events
                .extend(committed_code_change_events(
                    scope,
                    &runtime_before,
                    &runtime,
                    &local_draft.effects,
                ));
        }

        if local_draft.halt_requested {
            outer_draft.halt_requested = true;
            return CustomOutcome::Halted;
        }
        if threads
            .iter()
            .all(|thread| thread.phase == ExecutionPhase::Terminated)
        {
            return CustomOutcome::Returned;
        }
        if cycle_detector.as_mut().is_some_and(|detector| {
            detector.observe(
                &registers,
                &memory,
                &input,
                &runtime,
                &threads,
                &caller.data_stack,
            )
        }) {
            if let Err(overflow) = budget.exhaust_custom_cycle() {
                outer_draft.fault = Some(VmFault::MetricCounterOverflow(overflow));
                return CustomOutcome::Failed;
            }
            outer_draft.work_limit_exceeded = true;
            return CustomOutcome::WorkLimit;
        }
        let Some(next_internal_step) = internal_step.checked_add(1) else {
            outer_draft.fault = Some(VmFault::InternalInvariantViolation);
            return CustomOutcome::Failed;
        };
        internal_step = next_internal_step;
    }
}

fn initial_custom_threads(program: &ScopedProgram, invocation_seed: u64) -> Vec<ThreadState> {
    let mut threads: Vec<_> = program
        .main
        .cells
        .iter()
        .enumerate()
        .filter_map(|(index, cell)| {
            let direction = cell.entry?;
            let id = u64::try_from(index).ok()?;
            // Explicit Entries and verified dimensions fit the portable index space. IDs are re-densified below for row order.
            Some((index, direction, id))
        })
        .enumerate()
        .map(|(ordinal, (index, direction, _))| {
            let id = ordinal as u64;
            ThreadState::initial(
                id,
                Coordinate {
                    x: index % program.main.width,
                    y: index / program.main.width,
                },
                direction,
                internal_thread_state(invocation_seed, id),
            )
        })
        .collect();
    if threads.is_empty() {
        threads.push(ThreadState::initial(
            0,
            Coordinate { x: 0, y: 0 },
            Direction::Right,
            internal_thread_state(invocation_seed, 0),
        ));
    }
    threads
}

fn record_primary(
    primary: PrimaryInstruction,
    metrics: &mut crate::RuntimeMetrics,
    draft: &mut StepDraft,
) {
    if let Some(kind) = InstructionKind::from_primary(primary) {
        record_operation(metrics, kind, draft);
    }
}

fn first_entry(board: &Board) -> Option<(Coordinate, Direction)> {
    board
        .cells
        .iter()
        .enumerate()
        .find_map(|(index, cell)| {
            cell.entry.map(|direction| {
                (
                    Coordinate {
                        x: index % board.width,
                        y: index / board.width,
                    },
                    direction,
                )
            })
        })
        .or(Some((Coordinate { x: 0, y: 0 }, Direction::Right)))
}

fn cell_id(
    code_grid: CodeGridId,
    board: BoardId,
    folded_block: Option<Slot>,
    position: Coordinate,
) -> StaticCellId {
    StaticCellId {
        code_grid,
        board,
        folded_block,
        position,
    }
}

fn memory_location(mode: ExecutionMode, transition_id: u64, address: BigInt) -> MemoryLocationId {
    let space = match (mode.code_grid, mode.scope) {
        (CodeGridId::Outer, _) => MemorySpaceId::Outer,
        (
            CodeGridId::Custom(_),
            ExecutionScope::Custom {
                caller_thread_id,
                custom_id,
                ..
            },
        ) => MemorySpaceId::CustomInvocation {
            transition_id,
            caller_thread_id,
            custom_id,
        },
        _ => MemorySpaceId::Outer,
    };
    MemoryLocationId { space, address }
}

fn stage_register(thread: &ThreadState, value: Value, draft: &mut StepDraft) {
    draft.effects.register_writes.push(RegisterWrite {
        thread_id: thread.id,
        register: thread.register_pointer,
        value,
    });
}

fn move_current(
    thread: &mut ThreadState,
    step: u64,
    runtime: &ScopedProgram,
    config: VmConfig,
    draft: &mut StepDraft,
    mode: ExecutionMode,
) {
    if let ExecutionPhase::Fold {
        fold_id,
        internal_position,
        internal_direction: _,
        saved_outer_direction,
        outer_repeat,
    } = thread.phase
    {
        let Some(board) = runtime_board(runtime, thread.board) else {
            draft.fault = Some(VmFault::InternalInvariantViolation);
            return;
        };
        let Some(block) = board.folded_blocks.get(&fold_id) else {
            draft.fault = Some(VmFault::InternalInvariantViolation);
            return;
        };
        match advance_folded(internal_position, thread.direction, &block.cells) {
            Some(FoldStep::Moved(next)) => {
                thread.phase = ExecutionPhase::Fold {
                    fold_id,
                    internal_position: next,
                    internal_direction: thread.direction,
                    saved_outer_direction,
                    outer_repeat,
                };
            }
            Some(FoldStep::VerticalExit(_)) => {
                thread.direction = saved_outer_direction;
                thread.phase = ExecutionPhase::FoldResume {
                    saved_outer_direction,
                    outer_repeat,
                };
            }
            None => draft.fault = Some(VmFault::InternalInvariantViolation),
        }
    } else {
        move_normal_cell(thread, step, runtime, config, draft, mode);
    }
}

fn move_normal_cell(
    thread: &mut ThreadState,
    _step: u64,
    runtime: &ScopedProgram,
    _config: VmConfig,
    draft: &mut StepDraft,
    _mode: ExecutionMode,
) {
    let board = runtime_board(runtime, thread.board).unwrap_or(&runtime.main);
    if let Some(next) = move_normal(thread.position, thread.direction, board.width, board.height) {
        thread.position = next;
    } else {
        draft.fault = Some(VmFault::InternalInvariantViolation);
    }
}

fn condition_matches(
    prefix: Option<codegrid_model::ConditionPrefix>,
    thread: &ThreadState,
    registers: &[Value; 10],
    metrics: &mut crate::RuntimeMetrics,
    draft: &mut StepDraft,
    mode: ExecutionMode,
    cell: crate::StaticCellId,
) -> bool {
    let Some(prefix) = prefix else {
        return true;
    };
    record_operation(metrics, InstructionKind::Condition, draft);
    let matched = match prefix {
        codegrid_model::ConditionPrefix::Flag => thread.status_flag == 1,
        _ => registers[usize::from(thread.register_pointer)] == prefix.value(),
    };
    if mode.scope == crate::ExecutionScope::Outer && draft.collect_observations {
        draft.conditions.push(crate::ConditionObservation {
            thread_id: thread.id,
            cell,
            matched,
        });
    }
    matched
}
