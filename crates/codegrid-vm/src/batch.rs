use std::collections::BTreeMap;
use std::num::{NonZeroU64, NonZeroUsize};

use codegrid_ir::VerifiedProgram;
use codegrid_model::Value;

use crate::{
    MemoryAddress, RunOutcome, RuntimeCodeChange, Vm, VmConfig, VmInitializationError, VmStatus,
    WorkLimitExceeded,
};

/// Reusable, host-neutral execution for a sequence of independent VM cases.
///
/// The verified program is retained by the VM across cases. Starting a case
/// resets all mutable VM state, including runtime code and thread-local PRNG
/// state. Each case is bounded by an outer-step ceiling and each transition is
/// bounded by a deterministic dispatch ceiling. The caller controls which
/// cases to submit and may pause between calls to [`VmBatch::advance`].
pub struct VmBatch {
    vm: Vm,
    initial_memory: BTreeMap<MemoryAddress, Value>,
    maximum_steps_per_case: NonZeroU64,
    maximum_work_units_per_step: NonZeroU64,
    maximum_total_steps: Option<u64>,
    stop_after_outputs: Option<NonZeroUsize>,
    metrics: VmBatchMetrics,
    active_case: Option<ActiveCase>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VmBatchMetrics {
    pub cases_started: u64,
    pub cases_completed: u64,
    /// Committed outer transitions across all started cases.
    pub committed_steps: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VmBatchError {
    Initialization(VmInitializationError),
    CaseAlreadyActive,
    NoActiveCase,
    TotalStepLimitReached,
    CounterOverflow,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VmBatchStopReason {
    /// The VM committed a HALT transition.
    Halted,
    /// The VM ended in its terminal error state.
    Error,
    /// The configured output-count threshold was reached after a transition.
    OutputCountReached,
    /// The per-case outer-step ceiling was reached while the VM remained active.
    StepLimitReached,
    /// The deterministic per-transition work ceiling was reached.
    WorkLimitReached,
}

#[derive(Debug)]
struct ActiveCase {
    index: u64,
    attempted_steps: u64,
    runtime_code_changes: Vec<RuntimeCodeChange>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VmBatchCaseResult {
    /// Zero-based position in the sequence supplied by the host.
    pub case_index: u64,
    pub outcome: RunOutcome,
    pub status: VmStatus,
    /// Why this case ended. `status` remains `Running` for the three host-side
    /// stop conditions.
    pub stop_reason: VmBatchStopReason,
    /// Outer transition attempts made for this case, including a rolled-back
    /// transition stopped by the work ceiling.
    pub attempted_steps: u64,
    pub committed_steps: u64,
    /// Complete output sequence from this case.
    pub output: Vec<Value>,
    /// Actual committed runtime Primary changes, including Custom scopes.
    pub runtime_code_changes: Vec<RuntimeCodeChange>,
    pub work_limit_exceeded: Option<WorkLimitExceeded>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VmBatchAdvance {
    /// The current case remains running and can be resumed with another slice.
    Yielded {
        advanced_steps: u64,
        case_steps: u64,
        total_steps: u64,
    },
    CaseComplete(VmBatchCaseResult),
    /// The shared total step ceiling was reached before the active case ended.
    /// The active case remains available for inspection or abandonment.
    TotalStepLimitReached {
        advanced_steps: u64,
        case_steps: u64,
        total_steps: u64,
    },
}

impl VmBatch {
    pub fn new(
        program: VerifiedProgram,
        config: VmConfig,
        maximum_steps_per_case: NonZeroU64,
        maximum_work_units_per_step: NonZeroU64,
        maximum_total_steps: Option<u64>,
    ) -> Result<Self, VmBatchError> {
        let vm = Vm::new(program, [], config).map_err(VmBatchError::Initialization)?;
        Ok(Self {
            vm,
            initial_memory: BTreeMap::new(),
            maximum_steps_per_case,
            maximum_work_units_per_step,
            maximum_total_steps,
            stop_after_outputs: None,
            metrics: VmBatchMetrics::default(),
            active_case: None,
        })
    }

    /// Supplies the same initial sparse memory for every case.
    pub fn with_initial_memory(mut self, initial_memory: BTreeMap<MemoryAddress, Value>) -> Self {
        self.initial_memory = initial_memory;
        self
    }

    /// Completes each case after this many output values have been committed.
    ///
    /// The check happens between atomic outer transitions. If one transition
    /// commits more output values than the threshold, the complete output from
    /// that transition is retained.
    pub fn with_stop_after_outputs(mut self, maximum_outputs: NonZeroUsize) -> Self {
        self.stop_after_outputs = Some(maximum_outputs);
        self
    }

    /// Begins an independent case with the supplied input bytes.
    pub fn begin_case(&mut self, input: &[Value]) -> Result<u64, VmBatchError> {
        if self.active_case.is_some() {
            return Err(VmBatchError::CaseAlreadyActive);
        }
        if self
            .maximum_total_steps
            .is_some_and(|maximum| self.metrics.committed_steps >= maximum)
        {
            return Err(VmBatchError::TotalStepLimitReached);
        }
        let case_index = self.metrics.cases_started;
        let next_cases_started = case_index
            .checked_add(1)
            .ok_or(VmBatchError::CounterOverflow)?;
        self.vm
            .reset_for_batch(input, &self.initial_memory)
            .map_err(VmBatchError::Initialization)?;
        self.active_case = Some(ActiveCase {
            index: case_index,
            attempted_steps: 0,
            runtime_code_changes: Vec::new(),
        });
        self.metrics.cases_started = next_cases_started;
        Ok(case_index)
    }

    /// Runs at most one slice of outer transitions for the active case.
    ///
    /// The slice limit makes long batches resumable between calls. Dropping
    /// this value abandons the batch without retaining host callbacks or
    /// generating per-step trace events.
    pub fn advance(
        &mut self,
        maximum_steps_this_slice: NonZeroU64,
    ) -> Result<VmBatchAdvance, VmBatchError> {
        if self.active_case.is_none() {
            return Err(VmBatchError::NoActiveCase);
        }

        let mut advanced_steps = 0_u64;
        loop {
            let case_steps = self.vm.committed_steps();
            if self.vm.status() != VmStatus::Running {
                return self.complete_case(
                    self.outcome_for_status(),
                    self.stop_reason_for_status(),
                    None,
                );
            }
            if self.output_limit_reached() {
                return self.complete_case(
                    RunOutcome::StepLimitReached,
                    VmBatchStopReason::OutputCountReached,
                    None,
                );
            }
            if case_steps >= self.maximum_steps_per_case.get() {
                return self.complete_case(
                    RunOutcome::StepLimitReached,
                    VmBatchStopReason::StepLimitReached,
                    None,
                );
            }
            if self
                .maximum_total_steps
                .is_some_and(|maximum| self.metrics.committed_steps >= maximum)
            {
                return Ok(VmBatchAdvance::TotalStepLimitReached {
                    advanced_steps,
                    case_steps,
                    total_steps: self.metrics.committed_steps,
                });
            }
            if advanced_steps >= maximum_steps_this_slice.get() {
                return Ok(VmBatchAdvance::Yielded {
                    advanced_steps,
                    case_steps,
                    total_steps: self.metrics.committed_steps,
                });
            }

            let previous_steps = case_steps;
            advanced_steps = advanced_steps
                .checked_add(1)
                .ok_or(VmBatchError::CounterOverflow)?;
            if let Some(case) = self.active_case.as_mut() {
                case.attempted_steps = case
                    .attempted_steps
                    .checked_add(1)
                    .ok_or(VmBatchError::CounterOverflow)?;
            }
            match self
                .vm
                .step_with_code_changes_and_work_limit(self.maximum_work_units_per_step)
            {
                Ok((status, code_changes)) => {
                    if let Some(case) = self.active_case.as_mut() {
                        case.runtime_code_changes.extend(code_changes);
                    }
                    let committed = self.vm.committed_steps() - previous_steps;
                    self.metrics.committed_steps = self
                        .metrics
                        .committed_steps
                        .checked_add(committed)
                        .ok_or(VmBatchError::CounterOverflow)?;
                    if status != VmStatus::Running {
                        return self.complete_case(
                            self.outcome_for_status(),
                            self.stop_reason_for_status(),
                            None,
                        );
                    }
                    if self.output_limit_reached() {
                        return self.complete_case(
                            RunOutcome::StepLimitReached,
                            VmBatchStopReason::OutputCountReached,
                            None,
                        );
                    }
                }
                Err(exceeded) => {
                    return self.complete_case(
                        RunOutcome::WorkLimitReached,
                        VmBatchStopReason::WorkLimitReached,
                        Some(exceeded),
                    );
                }
            }
        }
    }

    pub const fn metrics(&self) -> VmBatchMetrics {
        self.metrics
    }

    pub const fn has_active_case(&self) -> bool {
        self.active_case.is_some()
    }

    fn outcome_for_status(&self) -> RunOutcome {
        match self.vm.status() {
            VmStatus::Halted => RunOutcome::Halted,
            VmStatus::Error => RunOutcome::Error,
            VmStatus::Running => RunOutcome::StepLimitReached,
        }
    }

    fn stop_reason_for_status(&self) -> VmBatchStopReason {
        match self.vm.status() {
            VmStatus::Halted => VmBatchStopReason::Halted,
            VmStatus::Error => VmBatchStopReason::Error,
            VmStatus::Running => VmBatchStopReason::StepLimitReached,
        }
    }

    fn output_limit_reached(&self) -> bool {
        self.stop_after_outputs
            .is_some_and(|maximum| self.vm.snapshot_view().output().len() >= maximum.get())
    }

    fn complete_case(
        &mut self,
        outcome: RunOutcome,
        stop_reason: VmBatchStopReason,
        work_limit_exceeded: Option<WorkLimitExceeded>,
    ) -> Result<VmBatchAdvance, VmBatchError> {
        let case = self.active_case.take().ok_or(VmBatchError::NoActiveCase)?;
        self.metrics.cases_completed = self
            .metrics
            .cases_completed
            .checked_add(1)
            .ok_or(VmBatchError::CounterOverflow)?;
        Ok(VmBatchAdvance::CaseComplete(VmBatchCaseResult {
            case_index: case.index,
            outcome,
            status: self.vm.status(),
            stop_reason,
            attempted_steps: case.attempted_steps,
            committed_steps: self.vm.committed_steps(),
            output: self.vm.snapshot_view().output().to_vec(),
            runtime_code_changes: case.runtime_code_changes,
            work_limit_exceeded,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, num::NonZeroUsize};

    use codegrid_ir::{
        Board, Cell, CustomDefinition, Program, ScopedProgram, VerifiedProgram, IR_FORMAT_VERSION,
    };
    use codegrid_model::{AttachmentInstruction, Direction, PrimaryInstruction, Slot};

    use super::{VmBatch, VmBatchAdvance, VmBatchError, VmBatchStopReason};
    use crate::{RunOutcome, Vm, VmConfig, VmStatus};

    fn verified_main(cells: Vec<Cell>, width: usize, height: usize) -> VerifiedProgram {
        VerifiedProgram::new(Program {
            format_version: IR_FORMAT_VERSION,
            outer: ScopedProgram {
                main: Board {
                    width,
                    height,
                    cells,
                    folded_blocks: BTreeMap::new(),
                },
                functions: BTreeMap::new(),
            },
            customs: BTreeMap::new(),
        })
        .expect("batch test program must pass IR verification")
    }

    fn nonzero(value: u64) -> std::num::NonZeroU64 {
        std::num::NonZeroU64::new(value).expect("test limits are positive")
    }

    #[test]
    fn slices_resume_and_return_the_complete_output_sequence() {
        let program = verified_main(
            vec![
                Cell::entry(Direction::Right),
                Cell::instruction(PrimaryInstruction::Read, None),
                Cell::instruction(PrimaryInstruction::Add, None),
                Cell::instruction(PrimaryInstruction::Output, None),
                Cell::instruction(PrimaryInstruction::Output, None),
                Cell::instruction(PrimaryInstruction::Halt, None),
            ],
            6,
            1,
        );
        let config = VmConfig::new(0x1234);
        let mut batch = VmBatch::new(program.clone(), config, nonzero(12), nonzero(64), None)
            .expect("verified program must initialize");

        assert_eq!(batch.begin_case(&[255]).unwrap(), 0);
        assert!(matches!(
            batch.advance(nonzero(2)).unwrap(),
            VmBatchAdvance::Yielded {
                advanced_steps: 2,
                case_steps: 2,
                total_steps: 2,
            }
        ));
        assert!(matches!(
            batch.advance(nonzero(3)).unwrap(),
            VmBatchAdvance::Yielded {
                advanced_steps: 3,
                case_steps: 5,
                total_steps: 5,
            }
        ));
        let VmBatchAdvance::CaseComplete(first) = batch.advance(nonzero(2)).unwrap() else {
            panic!("the halt transition should complete the case")
        };
        assert_eq!(first.case_index, 0);
        assert_eq!(first.outcome, RunOutcome::Halted);
        assert_eq!(first.status, VmStatus::Halted);
        assert_eq!(first.stop_reason, VmBatchStopReason::Halted);
        assert_eq!(first.attempted_steps, 6);
        assert_eq!(first.committed_steps, 6);
        assert_eq!(first.output, [0, 0]);
        assert!(first.runtime_code_changes.is_empty());

        assert_eq!(batch.begin_case(&[7]).unwrap(), 1);
        let VmBatchAdvance::CaseComplete(second) = batch.advance(nonzero(12)).unwrap() else {
            panic!("the second case should halt")
        };
        let mut fresh = Vm::new(program, [7], config).expect("fresh VM should initialize");
        assert_eq!(fresh.run(12), RunOutcome::Halted);
        assert_eq!(second.case_index, 1);
        assert_eq!(second.output, [8, 8]);
        assert_eq!(second.output, fresh.snapshot_view().output());
        assert_eq!(second.committed_steps, fresh.committed_steps());
        assert_eq!(batch.metrics().cases_started, 2);
        assert_eq!(batch.metrics().cases_completed, 2);
        assert_eq!(batch.metrics().committed_steps, 12);
    }

    #[test]
    fn per_case_and_total_step_limits_are_independent_and_resumable() {
        let program = verified_main(vec![Cell::instruction(PrimaryInstruction::Add, None)], 1, 1);
        let mut batch = VmBatch::new(program, VmConfig::new(0), nonzero(3), nonzero(8), Some(5))
            .expect("verified program must initialize");

        batch.begin_case(&[]).unwrap();
        assert!(matches!(
            batch.advance(nonzero(2)).unwrap(),
            VmBatchAdvance::Yielded {
                advanced_steps: 2,
                case_steps: 2,
                total_steps: 2,
            }
        ));
        let VmBatchAdvance::CaseComplete(first) = batch.advance(nonzero(4)).unwrap() else {
            panic!("per-case step limit should finish the first case")
        };
        assert_eq!(first.outcome, RunOutcome::StepLimitReached);
        assert_eq!(first.status, VmStatus::Running);
        assert_eq!(first.stop_reason, VmBatchStopReason::StepLimitReached);
        assert_eq!(first.attempted_steps, 3);
        assert_eq!(first.committed_steps, 3);

        batch.begin_case(&[]).unwrap();
        assert!(matches!(
            batch.advance(nonzero(8)).unwrap(),
            VmBatchAdvance::TotalStepLimitReached {
                advanced_steps: 2,
                case_steps: 2,
                total_steps: 5,
            }
        ));
        assert!(batch.has_active_case());
        assert_eq!(batch.begin_case(&[]), Err(VmBatchError::CaseAlreadyActive));
        assert_eq!(batch.metrics().cases_started, 2);
        assert_eq!(batch.metrics().cases_completed, 1);
        assert_eq!(batch.metrics().committed_steps, 5);
    }

    #[test]
    fn work_ceiling_bounds_custom_dispatch_inside_one_outer_step() {
        let custom_id = Slot::new(0).expect("zero is a valid Custom id");
        let program = VerifiedProgram::new(Program {
            format_version: IR_FORMAT_VERSION,
            outer: ScopedProgram {
                main: Board {
                    width: 1,
                    height: 1,
                    cells: vec![Cell::instruction(
                        PrimaryInstruction::Custom(custom_id),
                        None,
                    )],
                    folded_blocks: BTreeMap::new(),
                },
                functions: BTreeMap::new(),
            },
            customs: BTreeMap::from([(
                custom_id,
                CustomDefinition {
                    program: ScopedProgram {
                        main: Board {
                            width: 2,
                            height: 1,
                            cells: vec![
                                Cell::entry(Direction::Right),
                                Cell::instruction(PrimaryInstruction::CustomReturn, None),
                            ],
                            folded_blocks: BTreeMap::new(),
                        },
                        functions: BTreeMap::new(),
                    },
                },
            )]),
        })
        .expect("Custom program must pass IR verification");
        let mut batch = VmBatch::new(program, VmConfig::new(0), nonzero(8), nonzero(1), None)
            .expect("verified program must initialize");
        batch.begin_case(&[]).unwrap();

        let VmBatchAdvance::CaseComplete(result) = batch.advance(nonzero(1)).unwrap() else {
            panic!("the work ceiling should complete the attempted case")
        };
        assert_eq!(result.outcome, RunOutcome::WorkLimitReached);
        assert_eq!(result.status, VmStatus::Running);
        assert_eq!(result.stop_reason, VmBatchStopReason::WorkLimitReached);
        assert_eq!(result.attempted_steps, 1);
        assert_eq!(result.committed_steps, 0);
        assert_eq!(result.work_limit_exceeded.unwrap().maximum_work_units, 1);
    }

    #[test]
    fn self_modifying_changes_are_reported_and_code_resets_between_cases() {
        let program = verified_main(
            vec![
                Cell::entry(Direction::Right),
                Cell::instruction(PrimaryInstruction::Read, None),
                Cell::instruction(PrimaryInstruction::Decode, None),
                Cell::instruction(
                    PrimaryInstruction::Add,
                    Some(AttachmentInstruction::WriteCode),
                ),
                Cell::instruction(PrimaryInstruction::Halt, None),
            ],
            5,
            1,
        );
        let mut batch = VmBatch::new(program, VmConfig::new(0), nonzero(8), nonzero(32), None)
            .expect("verified program must initialize");

        for (input, expected) in [
            (33, PrimaryInstruction::Clear),
            (45, PrimaryInstruction::Sub),
        ] {
            batch.begin_case(&[input]).unwrap();
            let VmBatchAdvance::CaseComplete(result) = batch.advance(nonzero(8)).unwrap() else {
                panic!("self-modifying program should halt")
            };
            assert_eq!(result.runtime_code_changes.len(), 1);
            assert_eq!(
                result.runtime_code_changes[0].old,
                Some(PrimaryInstruction::Add)
            );
            assert_eq!(result.runtime_code_changes[0].new, Some(expected));
        }
    }

    #[test]
    fn output_count_stop_is_case_local_and_resets_between_cases() {
        let program = verified_main(
            vec![
                Cell::entry(Direction::Right),
                Cell::instruction(PrimaryInstruction::Read, None),
                Cell::instruction(PrimaryInstruction::Output, None),
                Cell::instruction(PrimaryInstruction::Output, None),
                Cell::instruction(PrimaryInstruction::Halt, None),
            ],
            5,
            1,
        );
        let mut batch = VmBatch::new(program, VmConfig::new(0), nonzero(12), nonzero(32), None)
            .expect("verified program must initialize")
            .with_stop_after_outputs(
                NonZeroUsize::new(1).expect("output count limit must be positive"),
            );

        batch.begin_case(&[3, 5]).unwrap();
        let VmBatchAdvance::CaseComplete(first) = batch.advance(nonzero(12)).unwrap() else {
            panic!("the first output should finish this case")
        };
        assert_eq!(first.case_index, 0);
        assert_eq!(first.output, [3]);
        assert_eq!(first.status, VmStatus::Running);
        assert_eq!(first.outcome, RunOutcome::StepLimitReached);
        assert_eq!(first.stop_reason, VmBatchStopReason::OutputCountReached);
        assert_eq!(first.committed_steps, 3);

        batch.begin_case(&[7, 9]).unwrap();
        let VmBatchAdvance::CaseComplete(second) = batch.advance(nonzero(12)).unwrap() else {
            panic!("the second case should stop at its own first output")
        };
        assert_eq!(second.case_index, 1);
        assert_eq!(second.output, [7]);
        assert_eq!(second.stop_reason, VmBatchStopReason::OutputCountReached);
        assert_eq!(second.committed_steps, 3);
        assert_eq!(batch.metrics().committed_steps, 6);
    }
}
