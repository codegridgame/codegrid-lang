use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;
use std::ops::Range;

use codegrid_ir::{Board, BoardId, CodeGridId, ScopedProgram, VerifiedProgram};
use codegrid_model::{
    AttachmentInstruction, ConditionPrefix, Direction, InstructionStackItem, PageDirection,
    PointerDirection, PrimaryInstruction, ShiftDirection, Slot, Value,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SymbolicExecutionOptions {
    pub include_steps: bool,
    pub summarize_affine_loops: bool,
}

impl SymbolicExecutionOptions {
    pub const DETAILED: Self = Self {
        include_steps: true,
        summarize_affine_loops: false,
    };

    pub const SUMMARY: Self = Self {
        include_steps: false,
        summarize_affine_loops: true,
    };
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
    TraceRangeUnavailable {
        start: u64,
        end: u64,
        available: u64,
    },
    InvalidTraceRange {
        start: u64,
        end: u64,
    },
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
            Self::TraceRangeUnavailable {
                start,
                end,
                available,
            } => write!(
                formatter,
                "trace range [{start}, {end}) exceeds {available} available VM steps"
            ),
            Self::InvalidTraceRange { start, end } => {
                write!(formatter, "invalid trace range [{start}, {end})")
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
    /// Exact logical VM transitions committed for this concrete input.
    pub vm_steps: u64,
    /// VM transitions actually committed while constructing this path.
    pub vm_steps_executed: u64,
    /// Logical transitions represented by loop summaries. This may overlap
    /// `vm_steps_executed`, because the concrete witness is still run by VM.
    pub summarized_vm_steps: u64,
    pub loop_summaries: Vec<AffineLoopSummary>,
    /// Symbolic register state at this path's final transition boundary.
    pub final_registers: [ByteExpr; 10],
    pub final_flag: BoolExpr,
    pub final_register_pointer: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegisterDelta {
    pub register: u8,
    /// Signed byte delta in the range -1..=1.
    pub delta: i16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AffineLoopSummary {
    /// Zero-based half-open logical step range for the summarized iterations.
    pub start_step: u64,
    pub end_step: u64,
    /// Symbolic byte counter at the first observed loop header.
    pub iterations: ByteExpr,
    pub sample_iterations: u8,
    pub steps_per_iteration: u64,
    pub covered_vm_steps: u64,
    pub counter_register: u8,
    pub counter_delta: i16,
    /// The summary is proven for every byte counter value through this bound.
    pub counter_max_value: u8,
    pub register_deltas: Vec<RegisterDelta>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EvaluatedSymbolicPath {
    pub path_conditions_match: bool,
    pub outputs: Vec<Value>,
    pub logical_vm_steps: u64,
    pub final_registers: [Value; 10],
    pub final_flag: bool,
    pub final_register_pointer: u8,
    /// True only when a loop summary proves outputs, final registers, final
    /// FLAG, pointer, and logical step count for this input family. The proof
    /// is valid only when `path_conditions_match` is also true. Unsummarized
    /// witness paths are not general formulas for their other inputs.
    pub full_input_family_proven: bool,
}

impl SymbolicPath {
    /// Evaluates this neutral path for another byte input tuple.
    ///
    /// A summarized path reports its exact logical step count for the input;
    /// ordinary paths report the concrete witness count stored in `vm_steps`.
    pub fn evaluate(
        &self,
        inputs: &[Value],
    ) -> Result<EvaluatedSymbolicPath, crate::ExpressionEvaluationError> {
        let path_conditions_match = self
            .path_conditions
            .iter()
            .map(|condition| {
                crate::expression::evaluate_bool(&self.expressions, *condition, inputs)
            })
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .all(|value| value);
        let outputs = self
            .outputs
            .iter()
            .map(|output| {
                crate::expression::evaluate_byte(&self.expressions, output.expression, inputs)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let final_registers = self
            .final_registers
            .iter()
            .map(|register| crate::expression::evaluate_byte(&self.expressions, *register, inputs))
            .collect::<Result<Vec<_>, _>>()?
            .try_into()
            .map_err(|_| crate::ExpressionEvaluationError::InvalidSummary)?;
        let final_flag =
            crate::expression::evaluate_bool(&self.expressions, self.final_flag, inputs)?;
        let mut logical_vm_steps = self.vm_steps;
        if let Some(summary) = self.loop_summaries.first() {
            let iterations = u64::from(crate::expression::evaluate_byte(
                &self.expressions,
                summary.iterations,
                inputs,
            )?);
            let base_steps = self
                .vm_steps
                .checked_sub(summary.covered_vm_steps)
                .ok_or(crate::ExpressionEvaluationError::InvalidSummary)?;
            logical_vm_steps = base_steps
                .checked_add(
                    iterations
                        .checked_mul(summary.steps_per_iteration)
                        .ok_or(crate::ExpressionEvaluationError::StepCountOverflow)?,
                )
                .ok_or(crate::ExpressionEvaluationError::StepCountOverflow)?;
        }
        Ok(EvaluatedSymbolicPath {
            path_conditions_match,
            outputs,
            logical_vm_steps,
            final_registers,
            final_flag,
            final_register_pointer: self.final_register_pointer,
            full_input_family_proven: !self.loop_summaries.is_empty() && path_conditions_match,
        })
    }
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

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct HeaderControlKey {
    cell: StaticCellId,
    direction: Direction,
    register_pointer: u8,
    page: codegrid_vm::Page,
}

#[derive(Clone, Debug)]
struct LoopHeaderSnapshot {
    trace_index: usize,
    committed_steps: u64,
    registers: [ByteExpr; 10],
    concrete_registers: [Value; 10],
    flag: BoolExpr,
    concrete_flag: u8,
    input_index: u32,
    output_count: usize,
}

#[derive(Clone, Debug)]
struct LoopHeaderSeries {
    baseline_conditions: BTreeSet<BoolExpr>,
    snapshots: Vec<LoopHeaderSnapshot>,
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
    execute_path_with_options(program, inputs, options, SymbolicExecutionOptions::DETAILED)
}

/// Executes one real VM path, with optional compact affine-loop summaries.
///
/// Summaries are produced only after checking two complete iterations and the
/// remainder of the concrete path against the same control and affine transfer.
/// Unsupported or ambiguous loops remain ordinary concrete symbolic paths.
pub fn execute_path_with_options(
    program: &VerifiedProgram,
    inputs: &[Value],
    options: SymbolicOptions,
    execution_options: SymbolicExecutionOptions,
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
    let mut loop_headers = BTreeMap::<HeaderControlKey, LoopHeaderSeries>::new();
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
            current_board,
            current_position,
            current_direction,
            phase,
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
                thread.board(),
                thread.position(),
                thread.direction(),
                phase,
            )
        };

        if execution_options.summarize_affine_loops
            && matches!(phase, ThreadPhaseSnapshot::Normal)
            && frame_depth == 0
            && resume_cell.is_none()
            && state.data_stack.is_empty()
            && state.instruction_stack.is_empty()
            && state.call_stack.is_empty()
            && state.memory.is_empty()
        {
            let cell = StaticCellId {
                code_grid: CodeGridId::Outer,
                board: current_board,
                folded_block: None,
                position: current_position,
            };
            if cell_parts(&runtime, cell).1 == Some(ConditionPrefix::Zero) {
                let registers = {
                    let view = vm.snapshot_view();
                    let thread = view
                        .threads()
                        .next()
                        .ok_or(SymbolicError::Invariant(SymbolicInvariant::MissingThread))?;
                    *thread.private_registers().unwrap_or(view.registers())
                };
                let key = HeaderControlKey {
                    cell,
                    direction: current_direction,
                    register_pointer,
                    page: page.clone(),
                };
                let series = loop_headers.entry(key).or_insert_with(|| LoopHeaderSeries {
                    baseline_conditions: conditions.clone(),
                    snapshots: Vec::new(),
                });
                series.snapshots.push(LoopHeaderSnapshot {
                    trace_index: trace.len(),
                    committed_steps: vm.snapshot_view().committed_steps(),
                    registers: state.registers,
                    concrete_registers: registers,
                    flag: state.flag,
                    concrete_flag: vm
                        .snapshot_view()
                        .threads()
                        .next()
                        .ok_or(SymbolicError::Invariant(SymbolicInvariant::MissingThread))?
                        .status_flag(),
                    input_index: state.input_index,
                    output_count: outputs.len(),
                });
            }
        }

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

    let vm_steps = vm.snapshot_view().committed_steps();
    let (final_register_pointer, final_concrete_flag) = {
        let view = vm.snapshot_view();
        let thread = view
            .threads()
            .next()
            .ok_or(SymbolicError::Invariant(SymbolicInvariant::MissingThread))?;
        (thread.register_pointer(), thread.status_flag())
    };
    let mut final_registers = state.registers;
    let mut final_flag = state.flag;
    let mut loop_summaries = Vec::new();
    if execution_options.summarize_affine_loops {
        if let Some(summary) = summarize_affine_loop(
            &mut arena,
            &mut conditions,
            &mut outputs,
            &trace,
            &loop_headers,
            vm_steps,
            options.max_steps,
            &termination,
            &mut final_registers,
            final_flag,
            final_concrete_flag,
        )? {
            loop_summaries.push(summary);
        }
    }
    let mut expressions = arena.nodes().to_vec();
    if !loop_summaries.is_empty() {
        compact_symbolic_expressions(
            &mut expressions,
            &mut conditions,
            &mut outputs,
            &mut loop_summaries,
            &mut final_registers,
            &mut final_flag,
        )?;
    }
    Ok(SymbolicPath {
        expressions,
        path_conditions: conditions.into_iter().collect(),
        outputs,
        steps: if execution_options.include_steps {
            trace
        } else {
            Vec::new()
        },
        termination,
        vm_steps,
        vm_steps_executed: vm_steps,
        summarized_vm_steps: loop_summaries
            .iter()
            .map(|summary| summary.covered_vm_steps)
            .sum(),
        loop_summaries,
        final_registers,
        final_flag,
        final_register_pointer,
    })
}

/// Replays the concrete VM from its initial state and returns an exact trace
/// slice using zero-based, half-open step indices. Out-of-range requests fail
/// instead of returning a silently truncated slice.
pub fn replay_trace_range(
    program: &VerifiedProgram,
    inputs: &[Value],
    options: SymbolicOptions,
    range: Range<u64>,
) -> Result<SymbolicPath, SymbolicError> {
    if range.start > range.end {
        return Err(SymbolicError::InvalidTraceRange {
            start: range.start,
            end: range.end,
        });
    }
    let mut path = execute_path(program, inputs, options)?;
    let available = u64::try_from(path.steps.len()).unwrap_or(u64::MAX);
    if range.end > available {
        return Err(SymbolicError::TraceRangeUnavailable {
            start: range.start,
            end: range.end,
            available,
        });
    }
    let start = usize::try_from(range.start).map_err(|_| SymbolicError::TraceRangeUnavailable {
        start: range.start,
        end: range.end,
        available,
    })?;
    let end = usize::try_from(range.end).map_err(|_| SymbolicError::TraceRangeUnavailable {
        start: range.start,
        end: range.end,
        available,
    })?;
    path.steps = path.steps[start..end].to_vec();
    Ok(path)
}

fn compact_symbolic_expressions(
    nodes: &mut Vec<ExpressionNode>,
    conditions: &mut BTreeSet<BoolExpr>,
    outputs: &mut [SymbolicOutput],
    summaries: &mut [AffineLoopSummary],
    final_registers: &mut [ByteExpr; 10],
    final_flag: &mut BoolExpr,
) -> Result<(), SymbolicError> {
    fn mark(
        index: u32,
        nodes: &[ExpressionNode],
        kept: &mut BTreeSet<u32>,
    ) -> Result<(), SymbolicError> {
        if !kept.insert(index) {
            return Ok(());
        }
        let node = nodes
            .get(index as usize)
            .ok_or(SymbolicError::Invariant(SymbolicInvariant::OutputMismatch))?;
        match node {
            ExpressionNode::Input { .. }
            | ExpressionNode::ByteConstant { .. }
            | ExpressionNode::BoolConstant { .. }
            | ExpressionNode::ArrayConstant { .. } => {}
            ExpressionNode::Add { left, right }
            | ExpressionNode::Subtract { left, right }
            | ExpressionNode::Nand { left, right }
            | ExpressionNode::ShiftLeft {
                value: left,
                amount: right,
            }
            | ExpressionNode::LogicalShiftRight {
                value: left,
                amount: right,
            }
            | ExpressionNode::Equal { left, right }
            | ExpressionNode::UnsignedLessThan { left, right }
            | ExpressionNode::UnsignedGreaterThan { left, right } => {
                mark(left.index(), nodes, kept)?;
                mark(right.index(), nodes, kept)?;
            }
            ExpressionNode::BitSet { value, .. } => mark(value.index(), nodes, kept)?,
            ExpressionNode::Not { value } => mark(value.index(), nodes, kept)?,
            ExpressionNode::And { values } | ExpressionNode::Or { values } => {
                for value in values {
                    mark(value.index(), nodes, kept)?;
                }
            }
            ExpressionNode::IfThenElse {
                condition,
                then_value,
                else_value,
            } => {
                mark(condition.index(), nodes, kept)?;
                mark(then_value.index(), nodes, kept)?;
                mark(else_value.index(), nodes, kept)?;
            }
            ExpressionNode::ArrayStore {
                array,
                address,
                value,
            } => {
                mark(array.index(), nodes, kept)?;
                mark(address.index(), nodes, kept)?;
                mark(value.index(), nodes, kept)?;
            }
            ExpressionNode::ArraySelect { array, address } => {
                mark(array.index(), nodes, kept)?;
                mark(address.index(), nodes, kept)?;
            }
        }
        Ok(())
    }

    let old_nodes = nodes.as_slice();
    let mut kept = BTreeSet::new();
    for condition in conditions.iter() {
        mark(condition.index(), old_nodes, &mut kept)?;
    }
    for output in outputs.iter() {
        mark(output.expression.index(), old_nodes, &mut kept)?;
    }
    for summary in summaries.iter() {
        mark(summary.iterations.index(), old_nodes, &mut kept)?;
    }
    for register in final_registers.iter() {
        mark(register.index(), old_nodes, &mut kept)?;
    }
    mark(final_flag.index(), old_nodes, &mut kept)?;
    let remap = kept
        .iter()
        .enumerate()
        .map(|(new, old)| (*old, new as u32))
        .collect::<BTreeMap<_, _>>();
    let mapped = |index: u32| {
        remap
            .get(&index)
            .copied()
            .ok_or(SymbolicError::Invariant(SymbolicInvariant::OutputMismatch))
    };
    let mut compacted = Vec::with_capacity(kept.len());
    for old_index in &kept {
        let node = old_nodes
            .get(*old_index as usize)
            .ok_or(SymbolicError::Invariant(SymbolicInvariant::OutputMismatch))?;
        let node = match node {
            ExpressionNode::Input { index } => ExpressionNode::Input { index: *index },
            ExpressionNode::ByteConstant { value } => {
                ExpressionNode::ByteConstant { value: *value }
            }
            ExpressionNode::BoolConstant { value } => {
                ExpressionNode::BoolConstant { value: *value }
            }
            ExpressionNode::Add { left, right } => ExpressionNode::Add {
                left: ByteExpr(mapped(left.index())?),
                right: ByteExpr(mapped(right.index())?),
            },
            ExpressionNode::Subtract { left, right } => ExpressionNode::Subtract {
                left: ByteExpr(mapped(left.index())?),
                right: ByteExpr(mapped(right.index())?),
            },
            ExpressionNode::Nand { left, right } => ExpressionNode::Nand {
                left: ByteExpr(mapped(left.index())?),
                right: ByteExpr(mapped(right.index())?),
            },
            ExpressionNode::ShiftLeft { value, amount } => ExpressionNode::ShiftLeft {
                value: ByteExpr(mapped(value.index())?),
                amount: ByteExpr(mapped(amount.index())?),
            },
            ExpressionNode::LogicalShiftRight { value, amount } => {
                ExpressionNode::LogicalShiftRight {
                    value: ByteExpr(mapped(value.index())?),
                    amount: ByteExpr(mapped(amount.index())?),
                }
            }
            ExpressionNode::Equal { left, right } => ExpressionNode::Equal {
                left: ByteExpr(mapped(left.index())?),
                right: ByteExpr(mapped(right.index())?),
            },
            ExpressionNode::UnsignedLessThan { left, right } => ExpressionNode::UnsignedLessThan {
                left: ByteExpr(mapped(left.index())?),
                right: ByteExpr(mapped(right.index())?),
            },
            ExpressionNode::UnsignedGreaterThan { left, right } => {
                ExpressionNode::UnsignedGreaterThan {
                    left: ByteExpr(mapped(left.index())?),
                    right: ByteExpr(mapped(right.index())?),
                }
            }
            ExpressionNode::BitSet { value, bit } => ExpressionNode::BitSet {
                value: ByteExpr(mapped(value.index())?),
                bit: *bit,
            },
            ExpressionNode::Not { value } => ExpressionNode::Not {
                value: BoolExpr(mapped(value.index())?),
            },
            ExpressionNode::And { values } => ExpressionNode::And {
                values: values
                    .iter()
                    .map(|value| mapped(value.index()).map(BoolExpr))
                    .collect::<Result<_, _>>()?,
            },
            ExpressionNode::Or { values } => ExpressionNode::Or {
                values: values
                    .iter()
                    .map(|value| mapped(value.index()).map(BoolExpr))
                    .collect::<Result<_, _>>()?,
            },
            ExpressionNode::IfThenElse {
                condition,
                then_value,
                else_value,
            } => ExpressionNode::IfThenElse {
                condition: BoolExpr(mapped(condition.index())?),
                then_value: ByteExpr(mapped(then_value.index())?),
                else_value: ByteExpr(mapped(else_value.index())?),
            },
            ExpressionNode::ArrayConstant { default_value } => ExpressionNode::ArrayConstant {
                default_value: *default_value,
            },
            ExpressionNode::ArrayStore {
                array,
                address,
                value,
            } => ExpressionNode::ArrayStore {
                array: ArrayExpr(mapped(array.index())?),
                address: ByteExpr(mapped(address.index())?),
                value: ByteExpr(mapped(value.index())?),
            },
            ExpressionNode::ArraySelect { array, address } => ExpressionNode::ArraySelect {
                array: ArrayExpr(mapped(array.index())?),
                address: ByteExpr(mapped(address.index())?),
            },
        };
        compacted.push(node);
    }
    *conditions = conditions
        .iter()
        .map(|condition| mapped(condition.index()).map(BoolExpr))
        .collect::<Result<_, _>>()?;
    for output in outputs {
        output.expression = ByteExpr(mapped(output.expression.index())?);
    }
    for summary in summaries {
        summary.iterations = ByteExpr(mapped(summary.iterations.index())?);
    }
    for register in final_registers {
        *register = ByteExpr(mapped(register.index())?);
    }
    *final_flag = BoolExpr(mapped(final_flag.index())?);
    *nodes = compacted;
    Ok(())
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct AffineForm {
    coefficients: BTreeMap<u32, u8>,
    constant: u8,
}

fn summarize_affine_loop(
    arena: &mut ExpressionArena,
    conditions: &mut BTreeSet<BoolExpr>,
    outputs: &mut [SymbolicOutput],
    trace: &[SymbolicStep],
    headers: &BTreeMap<HeaderControlKey, LoopHeaderSeries>,
    vm_steps: u64,
    max_steps: u32,
    termination: &PathTermination,
    final_registers: &mut [ByteExpr; 10],
    final_flag: BoolExpr,
    final_concrete_flag: u8,
) -> Result<Option<AffineLoopSummary>, SymbolicError> {
    for (key, series) in headers {
        let snapshots = &series.snapshots;
        if snapshots.len() < 3 {
            continue;
        }
        let first = &snapshots[0];
        let last = snapshots.last().expect("three snapshots exist");
        let counter = usize::from(key.register_pointer);
        let sample_iterations = first.concrete_registers[counter];
        if sample_iterations < 2
            || last.concrete_registers[counter] != 0
            || u64::try_from(snapshots.len() - 1).ok() != Some(u64::from(sample_iterations))
            || first.output_count != last.output_count
            || first.input_index != last.input_index
            || first.flag != last.flag
            || first.concrete_flag != last.concrete_flag
            || last.committed_steps > vm_steps
            || !matches!(
                termination,
                PathTermination::Halted | PathTermination::OutputLimitReached { .. }
            )
        {
            continue;
        }

        let first_cycle = &snapshots[0..2];
        let Some(steps_per_iteration) = cycle_step_count(first_cycle) else {
            continue;
        };
        let mut signature_ok = true;
        for pair in snapshots.windows(2) {
            if pair[1]
                .committed_steps
                .saturating_sub(pair[0].committed_steps)
                != steps_per_iteration
                || !cycle_trace_matches(
                    trace,
                    pair[0].trace_index,
                    pair[1].trace_index,
                    trace,
                    first_cycle[0].trace_index,
                    first_cycle[1].trace_index,
                )
                || pair[0].input_index != pair[1].input_index
                || pair[0].output_count != pair[1].output_count
                || pair[0].flag != pair[1].flag
                || pair[0].concrete_flag != pair[1].concrete_flag
            {
                signature_ok = false;
                break;
            }
        }
        if !signature_ok {
            continue;
        }

        let mut deltas = Vec::new();
        let mut counter_delta = None;
        let mut affine_ok = true;
        for register in 0..10 {
            let mut delta = None;
            for pair in snapshots.windows(2) {
                let (Ok(before), Ok(after)) = (
                    affine_form(pair[0].registers[register], arena.nodes()),
                    affine_form(pair[1].registers[register], arena.nodes()),
                ) else {
                    affine_ok = false;
                    break;
                };
                let Some(current_delta) = affine_delta(&before, &after) else {
                    affine_ok = false;
                    break;
                };
                if delta.is_some_and(|value| value != current_delta) {
                    affine_ok = false;
                    break;
                }
                if pair[1].concrete_registers[register]
                    != pair[0].concrete_registers[register].wrapping_add(current_delta as u8)
                {
                    affine_ok = false;
                    break;
                }
                delta = Some(current_delta);
            }
            if !affine_ok {
                break;
            }
            let value = delta.unwrap_or(0);
            if value != 0 && value != 1 && value != -1 {
                affine_ok = false;
                break;
            }
            if register == counter {
                counter_delta = Some(value);
            }
            if value != 0 {
                deltas.push(RegisterDelta {
                    register: register as u8,
                    delta: value,
                });
            }
        }
        if !affine_ok || counter_delta != Some(-1) {
            continue;
        }

        // The loop's final exit and its suffix must not introduce another
        // data-dependent branch or mutate the affine state before output.
        if !safe_exit_suffix(trace, last.trace_index, outputs, last) {
            continue;
        }
        let final_flag_constant = match arena.nodes().get(final_flag.index() as usize) {
            Some(ExpressionNode::BoolConstant { value }) => u8::from(*value),
            _ => continue,
        };
        if final_flag_constant != final_concrete_flag {
            continue;
        }
        let start_step = first.committed_steps;
        let end_step = last.committed_steps;
        let covered_vm_steps = end_step.saturating_sub(start_step);
        let Some(base_steps) = vm_steps.checked_sub(covered_vm_steps) else {
            continue;
        };
        let Some(worst_case_steps) = u64::from(u8::MAX)
            .checked_mul(steps_per_iteration)
            .and_then(|loop_steps| base_steps.checked_add(loop_steps))
        else {
            continue;
        };
        if worst_case_steps > u64::from(max_steps) {
            continue;
        }
        let iterations = first.registers[counter];
        let mut register_formulas = first.registers;
        for delta in &deltas {
            let register = usize::from(delta.register);
            register_formulas[register] = match delta.delta {
                1 => arena.add(first.registers[register], iterations)?,
                -1 => arena.subtract(first.registers[register], iterations)?,
                _ => unreachable!(),
            };
        }
        let Some(replacements) = register_replacements(last.registers, register_formulas) else {
            continue;
        };
        let output_start = first.output_count;
        let mut generalized_outputs = outputs.to_vec();
        let mut outputs_ok = true;
        for output in generalized_outputs.iter_mut().skip(output_start) {
            let Some(replacement) = replacements.get(&output.expression).copied() else {
                outputs_ok = false;
                break;
            };
            output.expression = replacement;
        }
        if !outputs_ok || outputs.len() == output_start {
            continue;
        }
        let mut generalized_registers = *final_registers;
        for register in 0..10 {
            if generalized_registers[register] != last.registers[register] {
                outputs_ok = false;
                break;
            }
            generalized_registers[register] = register_formulas[register];
        }
        if !outputs_ok {
            continue;
        }

        let mut generalized_conditions = conditions.clone();
        let mut loop_counter_expressions = BTreeSet::new();
        for snapshot in snapshots {
            loop_counter_expressions.insert(snapshot.registers[counter]);
        }
        generalized_conditions.retain(|condition| {
            series.baseline_conditions.contains(condition)
                || !condition_is_zero_test(*condition, &loop_counter_expressions, arena.nodes())
        });
        *conditions = generalized_conditions;
        outputs.clone_from_slice(&generalized_outputs);
        *final_registers = generalized_registers;
        return Ok(Some(AffineLoopSummary {
            start_step,
            end_step,
            iterations,
            sample_iterations,
            steps_per_iteration,
            covered_vm_steps,
            counter_register: counter as u8,
            counter_delta: -1,
            counter_max_value: u8::MAX,
            register_deltas: deltas,
        }));
    }
    Ok(None)
}

pub(super) fn register_replacements(
    final_registers: [ByteExpr; 10],
    generalized_registers: [ByteExpr; 10],
) -> Option<BTreeMap<ByteExpr, ByteExpr>> {
    let mut replacements = BTreeMap::new();
    for (final_expression, generalized_expression) in
        final_registers.into_iter().zip(generalized_registers)
    {
        if replacements
            .insert(final_expression, generalized_expression)
            .is_some_and(|existing| existing != generalized_expression)
        {
            return None;
        }
    }
    Some(replacements)
}

fn cycle_step_count(pair: &[LoopHeaderSnapshot]) -> Option<u64> {
    let [first, second] = pair else {
        return None;
    };
    let steps = second.committed_steps.checked_sub(first.committed_steps)?;
    (steps > 0).then_some(steps)
}

fn cycle_trace_matches(
    trace: &[SymbolicStep],
    left_start: usize,
    left_end: usize,
    baseline: &[SymbolicStep],
    baseline_start: usize,
    baseline_end: usize,
) -> bool {
    let Some(left) = trace.get(left_start..left_end) else {
        return false;
    };
    let Some(right) = baseline.get(baseline_start..baseline_end) else {
        return false;
    };
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .enumerate()
        .all(|(index, (actual, expected))| {
            actual.cells == expected.cells
                && actual.resume_cell == expected.resume_cell
                && actual.register_pointer == expected.register_pointer
                && actual.data_stack_top == expected.data_stack_top
                && actual.output == expected.output
                && actual.flag == expected.flag
                && actual.code_changes.is_empty()
                && actual.code_changes == expected.code_changes
                && actual.cells.len() == 1
                && actual.resume_cell.is_none()
                && actual.output.is_none()
                && actual.data_stack_top.is_none()
                && actual.cells[0].attachment.is_none()
                && (actual.cells[0].prefix.is_none()
                    || (index == 0
                        && actual.cells[0].prefix == Some(ConditionPrefix::Zero)
                        && actual.cells[0].condition_matched == Some(false)
                        && actual.cells[0].skipped))
                && matches!(
                    actual.cells[0].primary,
                    None | Some(
                        PrimaryInstruction::Add
                            | PrimaryInstruction::Sub
                            | PrimaryInstruction::MoveRegisterPointer(_)
                            | PrimaryInstruction::Direction(_)
                    )
                )
        })
        && left.first().is_some_and(|step| {
            step.cells[0].prefix == Some(ConditionPrefix::Zero)
                && step.cells[0].condition_matched == Some(false)
                && step.cells[0].skipped
        })
}

fn safe_exit_suffix(
    trace: &[SymbolicStep],
    start: usize,
    outputs: &[SymbolicOutput],
    last: &LoopHeaderSnapshot,
) -> bool {
    if outputs.len() <= last.output_count {
        return false;
    }
    trace.get(start..).is_some_and(|suffix| {
        suffix.iter().enumerate().all(|(index, step)| {
            step.code_changes.is_empty()
                && step.data_stack_top.is_none()
                && step.cells.len() == 1
                && step.cells[0].attachment.is_none()
                && (step.cells[0].prefix.is_none()
                    || (index == 0
                        && step.cells[0].prefix == Some(ConditionPrefix::Zero)
                        && step.cells[0].condition_matched == Some(true)
                        && !step.cells[0].skipped))
                && matches!(
                    step.cells[0].primary,
                    None | Some(
                        PrimaryInstruction::MoveRegisterPointer(_)
                            | PrimaryInstruction::Direction(_)
                            | PrimaryInstruction::Output
                            | PrimaryInstruction::Halt
                    )
                )
        })
    })
}

fn affine_form(
    expression: ByteExpr,
    nodes: &[ExpressionNode],
) -> Result<AffineForm, SymbolicError> {
    fn visit(
        expression: ByteExpr,
        nodes: &[ExpressionNode],
        memo: &mut BTreeMap<ByteExpr, AffineForm>,
    ) -> Result<AffineForm, SymbolicError> {
        if let Some(form) = memo.get(&expression) {
            return Ok(form.clone());
        }
        let node = nodes
            .get(expression.index() as usize)
            .ok_or(SymbolicError::ExpressionIndexOverflow)?;
        let form = match node {
            ExpressionNode::Input { index } => AffineForm {
                coefficients: BTreeMap::from([(*index, 1)]),
                constant: 0,
            },
            ExpressionNode::ByteConstant { value } => AffineForm {
                coefficients: BTreeMap::new(),
                constant: *value,
            },
            ExpressionNode::Add { left, right } => combine_affine(
                visit(*left, nodes, memo)?,
                visit(*right, nodes, memo)?,
                false,
            ),
            ExpressionNode::Subtract { left, right } => combine_affine(
                visit(*left, nodes, memo)?,
                visit(*right, nodes, memo)?,
                true,
            ),
            _ => return Err(SymbolicError::Invariant(SymbolicInvariant::OutputMismatch)),
        };
        memo.insert(expression, form.clone());
        Ok(form)
    }
    visit(expression, nodes, &mut BTreeMap::new())
}

fn combine_affine(left: AffineForm, right: AffineForm, subtract: bool) -> AffineForm {
    let mut coefficients = left.coefficients;
    for (index, value) in right.coefficients {
        let current = coefficients.get(&index).copied().unwrap_or_default();
        let next = if subtract {
            current.wrapping_sub(value)
        } else {
            current.wrapping_add(value)
        };
        if next == 0 {
            coefficients.remove(&index);
        } else {
            coefficients.insert(index, next);
        }
    }
    AffineForm {
        coefficients,
        constant: if subtract {
            left.constant.wrapping_sub(right.constant)
        } else {
            left.constant.wrapping_add(right.constant)
        },
    }
}

fn affine_delta(before: &AffineForm, after: &AffineForm) -> Option<i16> {
    (before.coefficients == after.coefficients)
        .then_some(after.constant.wrapping_sub(before.constant))
        .map(|value| match value {
            0 => 0,
            1 => 1,
            u8::MAX => -1,
            _ => i16::from(value),
        })
}

fn condition_is_zero_test(
    condition: BoolExpr,
    expressions: &BTreeSet<ByteExpr>,
    nodes: &[ExpressionNode],
) -> bool {
    let Some(node) = nodes.get(condition.index() as usize) else {
        return false;
    };
    match node {
        ExpressionNode::Equal { left, right } => {
            expressions.contains(left)
                && nodes.get(right.index() as usize)
                    == Some(&ExpressionNode::ByteConstant { value: 0 })
                || expressions.contains(right)
                    && nodes.get(left.index() as usize)
                        == Some(&ExpressionNode::ByteConstant { value: 0 })
        }
        ExpressionNode::Not { value } => {
            let Some(ExpressionNode::Equal { left, right }) = nodes.get(value.index() as usize)
            else {
                return false;
            };
            expressions.contains(left)
                && nodes.get(right.index() as usize)
                    == Some(&ExpressionNode::ByteConstant { value: 0 })
                || expressions.contains(right)
                    && nodes.get(left.index() as usize)
                        == Some(&ExpressionNode::ByteConstant { value: 0 })
        }
        _ => false,
    }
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
