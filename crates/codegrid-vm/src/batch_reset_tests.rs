use std::collections::BTreeMap;

use codegrid_ir::{
    Board, BoardId, Cell, Program, ScopedProgram, VerifiedProgram, IR_FORMAT_VERSION,
};
use codegrid_model::{Direction, InstructionStackItem, PrimaryInstruction};
use num_bigint::BigInt;

use crate::{
    Coordinate, ExecutionScope, MemoryAddress, RuntimeError, RuntimeErrorKind, Vm, VmConfig,
    VmStatus,
};

#[test]
fn batch_reset_matches_a_fresh_vm_after_mutating_every_runtime_state_group() {
    let program = VerifiedProgram::new(Program {
        format_version: IR_FORMAT_VERSION,
        outer: ScopedProgram {
            main: Board {
                width: 2,
                height: 1,
                cells: vec![
                    Cell::entry(Direction::Right),
                    Cell::instruction(PrimaryInstruction::Halt, None),
                ],
                folded_blocks: BTreeMap::new(),
            },
            functions: BTreeMap::new(),
        },
        customs: BTreeMap::new(),
    })
    .expect("batch reset test program must pass IR verification");
    let config = VmConfig::new(0xA5A5);
    let mut reused = Vm::new(program.clone(), [1, 2], config).unwrap();

    reused.registers = [91; 10];
    reused.memory.write(MemoryAddress::from(11), 219);
    reused.input.clear();
    reused.input.extend([77, 88]);
    reused.output.extend([99, 100]);
    reused.runtime_program.main.cells[1].primary = Some(PrimaryInstruction::Clear);
    reused.metrics.commit_step().unwrap();
    reused.status = VmStatus::Error;
    reused.terminal_fault = Some(crate::VmFault::InternalInvariantViolation);
    reused.terminal_errors.push(RuntimeError::new(
        1,
        ExecutionScope::Outer,
        RuntimeErrorKind::ConcurrentOutputConflict {
            thread_ids: vec![0, 1],
        },
    ));

    let thread = &mut reused.threads[0];
    thread.position = Coordinate { x: 1, y: 0 };
    thread.direction = Direction::Up;
    thread.register_pointer = 8;
    thread.status_flag = 1;
    thread.private_registers = Some([17; 10]);
    thread.page = BigInt::from(-19);
    thread.data_stack.push(31);
    thread.instruction_stack.push(
        InstructionStackItem::from_primary(PrimaryInstruction::Add).expect("Add is encodable"),
    );
    thread.call_stack.push(crate::thread::CallFrame {
        caller_board: BoardId::Main,
        call_position: Coordinate { x: 0, y: 0 },
        saved_direction: Direction::Left,
        saved_registers: Some([23; 10]),
        saved_register_pointer: 7,
        saved_status_flag: 1,
    });
    thread.phase = crate::thread::ExecutionPhase::Repeat {
        total: 5,
        completed: 3,
    };
    thread.rng = crate::SplitMix64::new(0xDEAD_BEEF);
    let stack_capacities = (
        thread.data_stack.capacity(),
        thread.instruction_stack.capacity(),
        thread.call_stack.capacity(),
    );

    let initial_memory = BTreeMap::from([(MemoryAddress::from(7), 64)]);
    reused.reset_for_batch(&[4, 5], &initial_memory).unwrap();
    let fresh = Vm::with_initial_memory(program, [4, 5], initial_memory, config).unwrap();

    assert_eq!(reused.snapshot(), fresh.snapshot());
    assert_eq!(
        reused.snapshot_view().input().copied().collect::<Vec<_>>(),
        [4, 5]
    );
    assert_eq!(reused.snapshot_view().output(), &[]);
    assert_eq!(
        (
            reused.threads[0].data_stack.capacity(),
            reused.threads[0].instruction_stack.capacity(),
            reused.threads[0].call_stack.capacity(),
        ),
        stack_capacities
    );
}
