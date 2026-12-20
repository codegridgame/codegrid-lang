use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;

use codegrid_ir::{Board, BoardId, CodeGridId, ScopedProgram, VerifiedProgram};
use codegrid_model::{
    AttachmentInstruction, ConditionPrefix, InstructionStackItem, PageDirection, PointerDirection,
    PrimaryInstruction, ShiftDirection, Slot, Value,
};
use codegrid_vm::{
    ExecutionScope, InstructionKind, RuntimeError, StaticCellId, ThreadPhaseSnapshot, Vm, VmConfig,
    VmEvent, VmFault, VmInitializationError, VmStatus,
};

use crate::expression::ExpressionArena;
use crate::{ArrayExpr, BoolExpr, ByteExpr, ExpressionNode};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SymbolicOptions {
    pub max_steps: u32,
    pub stop_after_outputs: Option<NonZeroUsize>,
    pub max_expression_nodes: Option<usize>,
    pub seed: u64,
}

impl SymbolicOptions {
    pub const fn new(max_steps: u32) -> Self {
        Self {
            max_steps,
            stop_after_outputs: None,
            max_expression_nodes: None,
            seed: 0,
        }
    }

    pub const fn with_stop_after_outputs(mut self, count: NonZeroUsize) -> Self {
        self.stop_after_outputs = Some(count);
        self
    }

    pub const fn with_max_expression_nodes(mut self, maximum: usize) -> Self {
        self.max_expression_nodes = Some(maximum);
        self
    }

    pub const fn with_seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SymbolicResourceLimit {
    ExpressionNodes,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SymbolicInvariant {
    MissingThread,
    MissingConditionObservation,
    MoreThanTwoCellsInOneTransition,
    InstructionDispatchMismatch,
    AttachmentDispatchMismatch,
    DataStackMismatch,
    InstructionStackMismatch,
    CallStackMismatch,
    CodeChangeWithoutWriteCode,
    MissingCodeSymbol,
    UnencodableInstruction,
    InputConsumptionMismatch,
    OutputMismatch,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SymbolicError {
    UnsupportedCustomDefinitions,
    UnsupportedInstruction {
        cell: StaticCellId,
        instruction: PrimaryInstruction,
    },
    MultipleMainThreads {
        count: usize,
    },
    VmInitialization(VmInitializationError),
    ResourceLimit(SymbolicResourceLimit),
    ExpressionIndexOverflow,
    Invariant(SymbolicInvariant),
}

impl fmt::Display for SymbolicError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedCustomDefinitions => {
                formatter.write_str("custom definitions are not supported by symbolic execution")
            }
            Self::UnsupportedInstruction { instruction, cell } => write!(
                formatter,
                "unsupported symbolic instruction {instruction:?} at {cell:?}"
            ),
            Self::MultipleMainThreads { count } => {
                write!(
                    formatter,
                    "symbolic execution requires one Main thread, got {count}"
                )
            }
            Self::VmInitialization(error) => {
                write!(formatter, "VM initialization failed: {error:?}")
            }
            Self::ResourceLimit(limit) => {
                write!(formatter, "symbolic resource limit reached: {limit:?}")
            }
            Self::ExpressionIndexOverflow => {
                formatter.write_str("symbolic expression index overflow")
            }
            Self::Invariant(invariant) => {
                write!(formatter, "symbolic VM invariant failed: {invariant:?}")
            }
        }
    }
}

impl Error for SymbolicError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PathTermination {
    Halted,
    StepLimitReached,
    OutputLimitReached {
        limit: usize,
    },
    RuntimeError {
        errors: Vec<RuntimeError>,
    },
    UnsupportedInstruction {
        instruction: PrimaryInstruction,
        step_index: u64,
    },
    VmFault(VmFault),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymbolicOutput {
    pub step_index: u64,
    pub value: Value,
    pub expression: ByteExpr,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CellVisit {
    pub cell: StaticCellId,
    pub primary: Option<PrimaryInstruction>,
    pub prefix: Option<ConditionPrefix>,
    pub attachment: Option<AttachmentInstruction>,
    pub condition_matched: Option<bool>,
    pub skipped: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodeChange {
    pub cell: StaticCellId,
    pub old: Option<PrimaryInstruction>,
    pub new: Option<PrimaryInstruction>,
    pub old_code: Option<u8>,
    pub new_code: Option<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymbolicStep {
    pub step_index: u64,
    pub cells: Vec<CellVisit>,
    pub resume_cell: Option<StaticCellId>,
    pub register_pointer: u8,
    pub register_value: Value,
    pub data_stack_top: Option<Value>,
    pub output: Option<Value>,
    pub flag: u8,
    pub code_changes: Vec<CodeChange>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymbolicPath {
    /// Solver-neutral, post-order expression nodes referenced by the fields below.
    pub expressions: Vec<ExpressionNode>,
    pub path_conditions: Vec<BoolExpr>,
    pub outputs: Vec<SymbolicOutput>,
    pub steps: Vec<SymbolicStep>,
    pub termination: PathTermination,
    pub vm_steps: u64,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct CodeLocation {
    code_grid: CodeGridId,
    board: BoardId,
    folded_block: Option<Slot>,
    x: usize,
    y: usize,
}

impl From<StaticCellId> for CodeLocation {
    fn from(cell: StaticCellId) -> Self {
        Self {
            code_grid: cell.code_grid,
            board: cell.board,
            folded_block: cell.folded_block,
            x: cell.position.x,
            y: cell.position.y,
        }
    }
}

#[derive(Clone, Debug)]
struct SavedSymbolicRegisters {
    registers: [ByteExpr; 10],
    flag: BoolExpr,
}

struct SymbolicState {
    registers: [ByteExpr; 10],
    flag: BoolExpr,
    data_stack: Vec<ByteExpr>,
    instruction_stack: Vec<ByteExpr>,
    actual_instruction_stack: Vec<InstructionStackItem>,
    call_stack: Vec<SavedSymbolicRegisters>,
    code: BTreeMap<CodeLocation, Option<ByteExpr>>,
    memory: BTreeMap<codegrid_vm::Page, ArrayExpr>,
    input_index: u32,
}

/// Validates the complete program surface handled by this symbolic executor.
///
/// The scan includes unreachable cells so callers cannot use a path that
/// silently omits an unsupported instruction from a claimed proof.
pub fn validate_supported(program: &VerifiedProgram) -> Result<(), SymbolicError> {
    if !program.program().customs.is_empty() {
        return Err(SymbolicError::UnsupportedCustomDefinitions);
    }

    validate_board(BoardId::Main, &program.program().outer.main)?;
    for (&slot, board) in &program.program().outer.functions {
        validate_board(BoardId::Function(slot), board)?;
    }
    Ok(())
}

fn validate_board(board_id: BoardId, board: &Board) -> Result<(), SymbolicError> {
    for (index, cell) in board.cells.iter().enumerate() {
        if let Some(instruction) = unsupported_instruction(cell.primary) {
            return Err(SymbolicError::UnsupportedInstruction {
                cell: StaticCellId {
                    code_grid: CodeGridId::Outer,
                    board: board_id,
                    folded_block: None,
                    position: codegrid_vm::Coordinate {
                        x: index % board.width,
                        y: index / board.width,
                    },
                },
                instruction,
            });
        }
    }
    for (&slot, fold) in &board.folded_blocks {
        for (x, primary) in fold.cells.iter().copied().enumerate() {
            if let Some(instruction) = unsupported_instruction(primary) {
                return Err(SymbolicError::UnsupportedInstruction {
                    cell: StaticCellId {
                        code_grid: CodeGridId::Outer,
                        board: board_id,
                        folded_block: Some(slot),
                        position: codegrid_vm::Coordinate { x, y: 0 },
                    },
                    instruction,
                });
            }
        }
    }
    Ok(())
}

fn unsupported_instruction(primary: Option<PrimaryInstruction>) -> Option<PrimaryInstruction> {
    match primary {
        Some(
            instruction @ (PrimaryInstruction::RandomDirection
            | PrimaryInstruction::Custom(_)
            | PrimaryInstruction::CustomReturn),
        ) => Some(instruction),
        _ => None,
    }
}

/// Executes one concrete VM path and records solver-neutral symbolic data.
///
/// Every committed transition is performed by `codegrid-vm`. The executor
/// follows only that concrete path and adds predicates that characterize the
/// data-dependent decisions made along it.
pub fn execute_path(
    program: &VerifiedProgram,
    inputs: &[Value],
    options: SymbolicOptions,
) -> Result<SymbolicPath, SymbolicError> {
    validate_supported(program)?;
    let mut vm = Vm::new(
        program.clone(),
        inputs.iter().copied(),
        VmConfig::new(options.seed),
    )
    .map_err(SymbolicError::VmInitialization)?;
    let thread_count = vm.snapshot_view().threads().count();
    if thread_count != 1 {
        return Err(SymbolicError::MultipleMainThreads {
            count: thread_count,
        });
    }

    let mut arena = ExpressionArena::new(options.max_expression_nodes);
    let zero = arena.byte_constant(0)?;
    let false_value = arena.bool_constant(false)?;
    let mut state = SymbolicState {
        registers: [zero; 10],
        flag: false_value,
        data_stack: Vec::new(),
        instruction_stack: Vec::new(),
        actual_instruction_stack: Vec::new(),
        call_stack: Vec::new(),
        code: initial_code_terms(program, &mut arena)?,
        memory: BTreeMap::new(),
        input_index: 0,
    };
    let mut conditions = BTreeSet::new();
    let mut outputs = Vec::new();
    let mut trace = Vec::new();
    let mut termination = PathTermination::StepLimitReached;

    for _ in 0..options.max_steps {
        let (
            runtime,
            register_pointer,
            current_value,
            page,
            frame_depth,
            initial_phase,
            resume_cell,
        ) = {
            let view = vm.snapshot_view();
            let thread = view
                .threads()
                .next()
                .ok_or(SymbolicError::Invariant(SymbolicInvariant::MissingThread))?;
            let phase = thread.phase();
            let resume_cell = matches!(
                phase,
                ThreadPhaseSnapshot::AfterCall | ThreadPhaseSnapshot::FoldResume { .. }
            )
            .then_some(StaticCellId {
                code_grid: CodeGridId::Outer,
                board: thread.board(),
                folded_block: None,
                position: thread.position(),
            });
            let pointer = thread.register_pointer();
            let registers = thread.private_registers().unwrap_or(view.registers());
            (
                view.runtime_program().clone(),
                pointer,
                registers[usize::from(pointer)],
                thread.page().clone(),
                thread.call_frames().count(),
                matches!(
                    phase,
                    ThreadPhaseSnapshot::Normal | ThreadPhaseSnapshot::Fold { .. }
                ),
                resume_cell,
            )
        };

        let prepared = vm.prepare_step();
        let operations = prepared.report().footprint.operations.clone();
        let result = prepared.commit();
        if let Some(fault) = result.fault {
            termination = PathTermination::VmFault(fault);
            break;
        }

        let after = vm.snapshot_view();
        let thread = after
            .threads()
            .next()
            .ok_or(SymbolicError::Invariant(SymbolicInvariant::MissingThread))?;
        let cell_ids = result
            .events
            .iter()
            .filter_map(|event| match event {
                VmEvent::CellReached {
                    scope: ExecutionScope::Outer,
                    cell,
                    ..
                } => Some(*cell),
                _ => None,
            })
            .collect::<Vec<_>>();
        if cell_ids.len() > 2 {
            return Err(SymbolicError::Invariant(
                SymbolicInvariant::MoreThanTwoCellsInOneTransition,
            ));
        }

        let mut cell_visits = Vec::with_capacity(cell_ids.len());
        let mut expected_dispatches = BTreeMap::<InstructionKind, u64>::new();
        let mut checked_kinds = BTreeSet::new();
        let mut unsupported = None;
        let mut consumed_inputs = 0usize;
        let mut active_page = page.clone();

        for (part, id) in cell_ids.iter().copied().enumerate() {
            let initial = initial_phase || part > 0;
            let (primary, prefix, attachment) = cell_parts(&runtime, id);
            let condition_matched = if prefix.is_some() {
                Some(
                    result
                        .conditions
                        .iter()
                        .find(|observation| observation.cell == id)
                        .ok_or(SymbolicError::Invariant(
                            SymbolicInvariant::MissingConditionObservation,
                        ))?
                        .matched,
                )
            } else {
                None
            };

            let current = state.registers[usize::from(register_pointer)];
            let mut execute = true;
            let symbolic_code = match state.code.get(&CodeLocation::from(id)).copied() {
                Some(code) => code,
                None => code_term(primary, &mut arena)?,
            };
            if let (Some(symbolic_code), Some(actual_code)) =
                (symbolic_code, instruction_code(primary))
            {
                constrain_code(&mut arena, &mut conditions, symbolic_code, actual_code)?;
            }

            if let Some(prefix) = prefix {
                let matched = condition_matched.ok_or(SymbolicError::Invariant(
                    SymbolicInvariant::MissingConditionObservation,
                ))?;
                let condition = if prefix == ConditionPrefix::Flag {
                    state.flag
                } else {
                    let expected = arena.byte_constant(prefix.value())?;
                    arena.equal(current, expected)?
                };
                conditions.insert(if matched {
                    condition
                } else {
                    arena.not(condition)?
                });
                execute = matched;
            }

            if execute
                && primary.is_some()
                && initial
                && attachment == Some(AttachmentInstruction::RepeatRegister)
            {
                let expected = arena.byte_constant(current_value)?;
                conditions.insert(arena.equal(current, expected)?);
                execute = current_value != 0;
            }

            if let Some(primary) = primary {
                if let Some(kind) = InstructionKind::from_primary(primary) {
                    checked_kinds.insert(kind);
                    if execute {
                        *expected_dispatches.entry(kind).or_default() += 1;
                    }
                }
            }

            if execute {
                if let Some(instruction) =
                    primary.and_then(|value| unsupported_instruction(Some(value)))
                {
                    unsupported = Some(instruction);
                }
            }

            if execute {
                if let Some(primary) = primary {
                    let register = usize::from(register_pointer);
                    let current = state.registers[register];
                    let mut write = None;
                    match primary {
                        PrimaryInstruction::Read => {
                            if usize::try_from(state.input_index).unwrap_or(usize::MAX)
                                < inputs.len()
                            {
                                write = Some(arena.input(state.input_index)?);
                                state.input_index = state
                                    .input_index
                                    .checked_add(1)
                                    .ok_or(SymbolicError::ExpressionIndexOverflow)?;
                                consumed_inputs += 1;
                                state.flag = arena.bool_constant(false)?;
                            } else {
                                state.flag = arena.bool_constant(true)?;
                            }
                        }
                        PrimaryInstruction::Clear => write = Some(arena.byte_constant(0)?),
                        PrimaryInstruction::Add => {
                            let maximum = arena.byte_constant(u8::MAX)?;
                            state.flag = arena.equal(current, maximum)?;
                            let one = arena.byte_constant(1)?;
                            write = Some(arena.add(current, one)?);
                        }
                        PrimaryInstruction::Sub => {
                            let zero = arena.byte_constant(0)?;
                            state.flag = arena.equal(current, zero)?;
                            let one = arena.byte_constant(1)?;
                            write = Some(arena.subtract(current, one)?);
                        }
                        PrimaryInstruction::Shift(direction) => {
                            let (bit, amount) = if direction == ShiftDirection::Left {
                                (7, 1)
                            } else {
                                (0, 1)
                            };
                            state.flag = arena.bit_set(current, bit)?;
                            let amount = arena.byte_constant(amount)?;
                            write = Some(if direction == ShiftDirection::Left {
                                arena.shift_left(current, amount)?
                            } else {
                                arena.logical_shift_right(current, amount)?
                            });
                        }
                        PrimaryInstruction::MoveRegisterPointer(direction) => {
                            state.flag = arena.bool_constant(match direction {
                                PointerDirection::Left => register_pointer == 0,
                                PointerDirection::Right => register_pointer == 9,
                            })?;
                        }
                        PrimaryInstruction::Push => state.data_stack.push(current),
                        PrimaryInstruction::PopAdd => {
                            state.flag = arena.bool_constant(true)?;
                            if let Some(value) = state.data_stack.pop() {
                                let sum = arena.add(current, value)?;
                                state.flag = arena.unsigned_less_than(sum, current)?;
                                write = Some(sum);
                            }
                        }
                        PrimaryInstruction::Compare => {
                            if let Some(value) = state.data_stack.last().copied() {
                                let is_equal = arena.equal(value, current)?;
                                let is_greater = arena.unsigned_greater_than(value, current)?;
                                let one = arena.byte_constant(1)?;
                                let two = arena.byte_constant(2)?;
                                let zero = arena.byte_constant(0)?;
                                let unequal = arena.if_then_else(is_greater, one, two)?;
                                write = Some(arena.if_then_else(is_equal, zero, unequal)?);
                            }
                        }
                        PrimaryInstruction::Nand => {
                            if let Some(value) = state.data_stack.pop() {
                                write = Some(arena.nand(value, current)?);
                            }
                        }
                        PrimaryInstruction::MemoryStore => {
                            if let Some(value) = state.data_stack.pop() {
                                let array = match state.memory.get(&active_page).copied() {
                                    Some(array) => array,
                                    None => arena.array_constant(0)?,
                                };
                                state.memory.insert(
                                    active_page.clone(),
                                    arena.array_store(array, current, value)?,
                                );
                            }
                        }
                        PrimaryInstruction::MemoryLoad => {
                            let array = match state.memory.get(&active_page).copied() {
                                Some(array) => array,
                                None => arena.array_constant(0)?,
                            };
                            state.data_stack.push(arena.array_select(array, current)?);
                        }
                        PrimaryInstruction::Decode => {
                            let decoded = InstructionStackItem::from_code(current_value);
                            let valid_codes = valid_instruction_codes();
                            let mut valid_tests = Vec::with_capacity(valid_codes.len());
                            for code in valid_codes {
                                let code = arena.byte_constant(code)?;
                                valid_tests.push(arena.equal(current, code)?);
                            }
                            let is_valid = arena.or(valid_tests)?;
                            if let Some(item) = decoded {
                                constrain_code(&mut arena, &mut conditions, current, item.code())?;
                                state.instruction_stack.push(current);
                                state.actual_instruction_stack.push(item);
                            } else {
                                conditions.insert(arena.not(is_valid)?);
                            }
                        }
                        PrimaryInstruction::Encode => {
                            if let Some(code) = state.instruction_stack.pop() {
                                let _ = state.actual_instruction_stack.pop().ok_or(
                                    SymbolicError::Invariant(
                                        SymbolicInvariant::InstructionStackMismatch,
                                    ),
                                )?;
                                write = Some(code);
                            }
                        }
                        PrimaryInstruction::CallRegister
                        | PrimaryInstruction::FoldedBlockRegister => {
                            if current_value > 9 {
                                let maximum_slot = arena.byte_constant(9)?;
                                conditions
                                    .insert(arena.unsigned_greater_than(current, maximum_slot)?);
                            } else {
                                let target = arena.byte_constant(current_value)?;
                                conditions.insert(arena.equal(current, target)?);
                            }
                            if thread.call_frames().count() > frame_depth {
                                state.call_stack.push(SavedSymbolicRegisters {
                                    registers: state.registers,
                                    flag: state.flag,
                                });
                            }
                        }
                        PrimaryInstruction::Call(_) => {
                            if thread.call_frames().count() > frame_depth {
                                state.call_stack.push(SavedSymbolicRegisters {
                                    registers: state.registers,
                                    flag: state.flag,
                                });
                            }
                        }
                        PrimaryInstruction::Return => {
                            if result.status != VmStatus::Error {
                                let saved = state.call_stack.pop().ok_or(
                                    SymbolicError::Invariant(SymbolicInvariant::CallStackMismatch),
                                )?;
                                state.registers = saved.registers;
                                state.flag = saved.flag;
                            }
                        }
                        PrimaryInstruction::Output => outputs.push(SymbolicOutput {
                            step_index: result.committed_steps,
                            value: current_value,
                            expression: current,
                        }),
                        PrimaryInstruction::OutputImmediate(digit) => {
                            let value = digit.get();
                            outputs.push(SymbolicOutput {
                                step_index: result.committed_steps,
                                value,
                                expression: arena.byte_constant(value)?,
                            });
                        }
                        PrimaryInstruction::Direction(_)
                        | PrimaryInstruction::FoldedBlock(_)
                        | PrimaryInstruction::Halt => {}
                        PrimaryInstruction::MovePage(direction) => match direction {
                            PageDirection::Increment => active_page += 1u8,
                            PageDirection::Decrement => active_page -= 1u8,
                        },
                        PrimaryInstruction::RandomDirection
                        | PrimaryInstruction::Custom(_)
                        | PrimaryInstruction::CustomReturn => {
                            unsupported = Some(primary);
                        }
                    }
                    if let Some(value) = write {
                        state.registers[register] = value;
                    }
                }
            }

            cell_visits.push(CellVisit {
                cell: id,
                primary,
                prefix,
                attachment,
                condition_matched,
                skipped: !execute,
            });
        }

        let mut reads_remaining = operations
            .get(&InstructionKind::ReadCode)
            .copied()
            .unwrap_or_default();
        let mut writes_remaining = operations
            .get(&InstructionKind::WriteCode)
            .copied()
            .unwrap_or_default();
        let mut sites = Vec::new();
        for visit in &cell_visits {
            let Some(
                attachment @ (AttachmentInstruction::ReadCode | AttachmentInstruction::WriteCode),
            ) = visit.attachment
            else {
                continue;
            };
            let matched = visit.condition_matched.unwrap_or(true);
            if matched {
                sites.push((visit.cell, visit.primary, attachment, false));
            }
        }
        if let Some(id) = resume_cell {
            let (primary, _, attachment) = cell_parts(&runtime, id);
            if let Some(
                attachment @ (AttachmentInstruction::ReadCode | AttachmentInstruction::WriteCode),
            ) = attachment
            {
                sites.push((id, primary, attachment, true));
            }
        }

        let mut updated_locations = BTreeSet::new();
        for (id, primary, attachment, is_resume) in sites {
            if !is_resume
                && matches!(
                    primary,
                    Some(
                        PrimaryInstruction::Call(_)
                            | PrimaryInstruction::FoldedBlock(_)
                            | PrimaryInstruction::FoldedBlockRegister
                            | PrimaryInstruction::Return
                            | PrimaryInstruction::Halt
                    )
                )
            {
                continue;
            }
            let remaining = match attachment {
                AttachmentInstruction::ReadCode => &mut reads_remaining,
                AttachmentInstruction::WriteCode => &mut writes_remaining,
                AttachmentInstruction::Repeat(_) | AttachmentInstruction::RepeatRegister => {
                    continue
                }
            };
            if *remaining == 0 {
                continue;
            }
            let location = CodeLocation::from(id);
            match attachment {
                AttachmentInstruction::ReadCode => {
                    let Some(item) = primary
                        .map(InstructionStackItem::from_primary)
                        .unwrap_or(Some(InstructionStackItem::Empty))
                    else {
                        continue;
                    };
                    let symbolic = state
                        .code
                        .get(&location)
                        .copied()
                        .flatten()
                        .or(code_term(primary, &mut arena)?)
                        .ok_or(SymbolicError::Invariant(
                            SymbolicInvariant::MissingCodeSymbol,
                        ))?;
                    constrain_code(&mut arena, &mut conditions, symbolic, item.code())?;
                    state.instruction_stack.push(symbolic);
                    state.actual_instruction_stack.push(item);
                    *remaining -= 1;
                }
                AttachmentInstruction::WriteCode => {
                    let actual_item = state.actual_instruction_stack.last().copied();
                    if id.folded_block.is_some()
                        && actual_item
                            .and_then(InstructionStackItem::primary)
                            .is_some_and(|value| !codegrid_ir::folded_primary_allowed(value, true))
                    {
                        continue;
                    }
                    if let Some(item) = actual_item {
                        let symbolic =
                            state
                                .instruction_stack
                                .pop()
                                .ok_or(SymbolicError::Invariant(
                                    SymbolicInvariant::InstructionStackMismatch,
                                ))?;
                        let popped = state.actual_instruction_stack.pop().ok_or(
                            SymbolicError::Invariant(SymbolicInvariant::InstructionStackMismatch),
                        )?;
                        if popped != item {
                            return Err(SymbolicError::Invariant(
                                SymbolicInvariant::InstructionStackMismatch,
                            ));
                        }
                        constrain_code(&mut arena, &mut conditions, symbolic, item.code())?;
                        let new_primary = item.primary();
                        if let Some(instruction) = unsupported_instruction(new_primary) {
                            unsupported = Some(instruction);
                        }
                        state.code.insert(location, Some(symbolic));
                        updated_locations.insert(location);
                    }
                    *remaining -= 1;
                }
                AttachmentInstruction::Repeat(_) | AttachmentInstruction::RepeatRegister => {
                    unreachable!()
                }
            }
        }
        if reads_remaining != 0 || writes_remaining != 0 {
            return Err(SymbolicError::Invariant(
                SymbolicInvariant::AttachmentDispatchMismatch,
            ));
        }

        for event in &result.events {
            if let VmEvent::CodeChanged {
                scope: ExecutionScope::Outer,
                cell,
                new,
                ..
            } = event
            {
                let location = CodeLocation::from(*cell);
                if !updated_locations.contains(&location) {
                    return Err(SymbolicError::Invariant(
                        SymbolicInvariant::CodeChangeWithoutWriteCode,
                    ));
                }
                if let Some(symbolic) = state.code.get(&location).copied().flatten() {
                    if let Some(instruction) = *new {
                        if let Some(unsupported_instruction) =
                            unsupported_instruction(Some(instruction))
                        {
                            unsupported = Some(unsupported_instruction);
                        } else if let Some(code) = instruction_code(Some(instruction)) {
                            constrain_code(&mut arena, &mut conditions, symbolic, code)?;
                        } else {
                            return Err(SymbolicError::Invariant(
                                SymbolicInvariant::UnencodableInstruction,
                            ));
                        }
                    } else {
                        constrain_code(
                            &mut arena,
                            &mut conditions,
                            symbolic,
                            InstructionStackItem::Empty.code(),
                        )?;
                    }
                } else {
                    return Err(SymbolicError::Invariant(
                        SymbolicInvariant::MissingCodeSymbol,
                    ));
                }
            }
        }

        for kind in checked_kinds {
            if operations.get(&kind).copied().unwrap_or_default()
                != expected_dispatches.get(&kind).copied().unwrap_or_default()
            {
                return Err(SymbolicError::Invariant(
                    SymbolicInvariant::InstructionDispatchMismatch,
                ));
            }
        }

        if thread.data_stack().len() != state.data_stack.len() {
            return Err(SymbolicError::Invariant(
                SymbolicInvariant::DataStackMismatch,
            ));
        }
        if thread.instruction_stack() != state.actual_instruction_stack.as_slice()
            || thread.instruction_stack().len() != state.instruction_stack.len()
        {
            return Err(SymbolicError::Invariant(
                SymbolicInvariant::InstructionStackMismatch,
            ));
        }
        if thread.call_frames().count() != state.call_stack.len() {
            return Err(SymbolicError::Invariant(
                SymbolicInvariant::CallStackMismatch,
            ));
        }

        let inputs_consumed_by_vm = result
            .events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    VmEvent::InputConsumed {
                        scope: ExecutionScope::Outer,
                        ..
                    }
                )
            })
            .count();
        if inputs_consumed_by_vm != consumed_inputs {
            return Err(SymbolicError::Invariant(
                SymbolicInvariant::InputConsumptionMismatch,
            ));
        }

        let step_outputs = &outputs[outputs
            .len()
            .saturating_sub(result.newly_emitted_output.len())..];
        if step_outputs
            .iter()
            .map(|output| output.value)
            .ne(result.newly_emitted_output.iter().copied())
        {
            return Err(SymbolicError::Invariant(SymbolicInvariant::OutputMismatch));
        }

        let changes = result
            .events
            .iter()
            .filter_map(|event| match event {
                VmEvent::CodeChanged {
                    scope: ExecutionScope::Outer,
                    cell,
                    old,
                    new,
                } => Some(CodeChange {
                    cell: *cell,
                    old: *old,
                    new: *new,
                    old_code: instruction_code(*old),
                    new_code: instruction_code(*new),
                }),
                _ => None,
            })
            .collect();
        let pointer = thread.register_pointer();
        let registers = thread.private_registers().unwrap_or(after.registers());
        trace.push(SymbolicStep {
            step_index: result.committed_steps,
            cells: cell_visits,
            resume_cell,
            register_pointer: pointer,
            register_value: registers[usize::from(pointer)],
            data_stack_top: thread.data_stack().last().copied(),
            output: after.output().first().copied(),
            flag: thread.status_flag(),
            code_changes: changes,
        });

        if let Some(instruction) = unsupported {
            termination = PathTermination::UnsupportedInstruction {
                instruction,
                step_index: result.committed_steps,
            };
            break;
        }
        if result.status == VmStatus::Error {
            termination = PathTermination::RuntimeError {
                errors: result.errors,
            };
            break;
        }
        if let Some(limit) = options.stop_after_outputs {
            if outputs.len() >= limit.get() {
                termination = PathTermination::OutputLimitReached { limit: limit.get() };
                break;
            }
        }
        if result.status == VmStatus::Halted {
            termination = PathTermination::Halted;
            break;
        }
    }

    Ok(SymbolicPath {
        expressions: arena.nodes().to_vec(),
        path_conditions: conditions.into_iter().collect(),
        outputs,
        steps: trace,
        termination,
        vm_steps: vm.snapshot_view().committed_steps(),
    })
}

fn initial_code_terms(
    program: &VerifiedProgram,
    arena: &mut ExpressionArena,
) -> Result<BTreeMap<CodeLocation, Option<ByteExpr>>, SymbolicError> {
    let mut terms = BTreeMap::new();
    add_board_code_terms(
        &mut terms,
        BoardId::Main,
        &program.program().outer.main,
        arena,
    )?;
    for (&slot, board) in &program.program().outer.functions {
        add_board_code_terms(&mut terms, BoardId::Function(slot), board, arena)?;
    }
    Ok(terms)
}

fn add_board_code_terms(
    terms: &mut BTreeMap<CodeLocation, Option<ByteExpr>>,
    board_id: BoardId,
    board: &Board,
    arena: &mut ExpressionArena,
) -> Result<(), SymbolicError> {
    for (index, cell) in board.cells.iter().enumerate() {
        terms.insert(
            CodeLocation {
                code_grid: CodeGridId::Outer,
                board: board_id,
                folded_block: None,
                x: index % board.width,
                y: index / board.width,
            },
            code_term(cell.primary, arena)?,
        );
    }
    for (&slot, fold) in &board.folded_blocks {
        for (x, primary) in fold.cells.iter().copied().enumerate() {
            terms.insert(
                CodeLocation {
                    code_grid: CodeGridId::Outer,
                    board: board_id,
                    folded_block: Some(slot),
                    x,
                    y: 0,
                },
                code_term(primary, arena)?,
            );
        }
    }
    Ok(())
}

fn code_term(
    primary: Option<PrimaryInstruction>,
    arena: &mut ExpressionArena,
) -> Result<Option<ByteExpr>, SymbolicError> {
    let code = match primary {
        Some(primary) => InstructionStackItem::from_primary(primary).map(|item| item.code()),
        None => Some(InstructionStackItem::Empty.code()),
    };
    code.map(|value| arena.byte_constant(value)).transpose()
}

fn instruction_code(primary: Option<PrimaryInstruction>) -> Option<u8> {
    match primary {
        Some(primary) => InstructionStackItem::from_primary(primary).map(|item| item.code()),
        None => Some(InstructionStackItem::Empty.code()),
    }
}

fn valid_instruction_codes() -> Vec<u8> {
    (0..=u8::MAX)
        .filter(|value| InstructionStackItem::from_code(*value).is_some())
        .collect()
}

fn constrain_code(
    arena: &mut ExpressionArena,
    conditions: &mut BTreeSet<BoolExpr>,
    expression: ByteExpr,
    code: u8,
) -> Result<(), SymbolicError> {
    match arena.constant_byte(expression) {
        Some(value) if value == code => Ok(()),
        Some(_) => Err(SymbolicError::Invariant(
            SymbolicInvariant::UnencodableInstruction,
        )),
        None => {
            let expected = arena.byte_constant(code)?;
            conditions.insert(arena.equal(expression, expected)?);
            Ok(())
        }
    }
}

fn cell_parts(
    program: &ScopedProgram,
    id: StaticCellId,
) -> (
    Option<PrimaryInstruction>,
    Option<ConditionPrefix>,
    Option<AttachmentInstruction>,
) {
    if id.code_grid != CodeGridId::Outer {
        return (None, None, None);
    }
    let board = match id.board {
        BoardId::Main => Some(&program.main),
        BoardId::Function(slot) => program.functions.get(&slot),
    };
    let Some(board) = board else {
        return (None, None, None);
    };
    if let Some(slot) = id.folded_block {
        let Some(fold) = board.folded_blocks.get(&slot) else {
            return (None, None, None);
        };
        return (
            fold.cells.get(id.position.x).copied().flatten(),
            fold.prefixes.get(&id.position.x).copied(),
            fold.attachments.get(&id.position.x).copied(),
        );
    }
    board
        .cell(id.position.x, id.position.y)
        .map(|cell| (cell.primary, cell.prefix, cell.attachment))
        .unwrap_or((None, None, None))
}
