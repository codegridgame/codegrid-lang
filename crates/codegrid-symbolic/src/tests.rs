use std::num::NonZeroUsize;

use codegrid_compiler::compile;

use crate::{
    execute_path, execute_path_with_options, replay_trace_range, validate_supported,
    ExpressionNode, PathTermination, SymbolicError, SymbolicExecutionOptions, SymbolicOptions,
    SymbolicResourceLimit,
};

fn verified(source: &str) -> codegrid_ir::VerifiedProgram {
    compile(source).expect("test source compiles")
}

fn run(source: &str, inputs: &[u8], steps: u32) -> crate::SymbolicPath {
    execute_path(&verified(source), inputs, SymbolicOptions::new(steps))
        .expect("symbolic path executes")
}

#[test]
fn output_limit_stops_after_the_requested_first_output() {
    let options =
        SymbolicOptions::new(32).with_stop_after_outputs(NonZeroUsize::new(1).expect("nonzero"));
    let path = execute_path(&verified("~> , + . ;"), &[4], options).unwrap();

    assert_eq!(path.outputs.len(), 1);
    assert_eq!(path.outputs[0].value, 5);
    assert!(matches!(
        path.termination,
        PathTermination::OutputLimitReached { limit: 1 }
    ));
    assert!(matches!(
        path.expressions[path.outputs[0].expression.index() as usize],
        ExpressionNode::Add { .. }
    ));
}

#[test]
fn a_path_can_return_multiple_symbolic_outputs() {
    let path = run("~> , . + . ;", &[9], 32);

    assert_eq!(
        path.outputs
            .iter()
            .map(|output| output.value)
            .collect::<Vec<_>>(),
        [9, 10]
    );
    assert_eq!(path.termination, PathTermination::Halted);
    assert!(matches!(
        path.expressions[path.outputs[0].expression.index() as usize],
        ExpressionNode::Input { index: 0 }
    ));
    assert!(matches!(
        path.expressions[path.outputs[1].expression.index() as usize],
        ExpressionNode::Add { .. }
    ));
}

#[test]
fn conditional_path_records_the_concrete_branch_predicate() {
    let path = run("~> , ?0+ . ;", &[0], 32);

    assert_eq!(path.outputs[0].value, 1);
    assert_eq!(path.path_conditions.len(), 1);
    let condition = path.path_conditions[0];
    assert!(matches!(
        path.expressions[condition.index() as usize],
        ExpressionNode::Equal { .. }
    ));
}

#[test]
fn subtraction_flag_conditions_follow_the_vm_underflow_result() {
    let options =
        SymbolicOptions::new(32).with_stop_after_outputs(NonZeroUsize::new(1).expect("nonzero"));
    let path = execute_path(&verified("~> , - ?!. ."), &[0, 9], options).unwrap();

    assert_eq!(path.outputs[0].value, u8::MAX);
    assert_eq!(path.path_conditions.len(), 1);
    assert!(matches!(
        path.expressions[path.path_conditions[0].index() as usize],
        ExpressionNode::Equal { .. }
    ));
}

#[test]
fn register_repeat_path_condition_captures_the_concrete_count() {
    let options =
        SymbolicOptions::new(32).with_stop_after_outputs(NonZeroUsize::new(1).expect("nonzero"));
    let path = execute_path(&verified("~> , +xr ."), &[2, 17], options).unwrap();

    assert_eq!(path.outputs[0].value, 4);
    assert_eq!(path.path_conditions.len(), 1);
    assert!(matches!(
        path.expressions[path.path_conditions[0].index() as usize],
        ExpressionNode::Equal { .. }
    ));
}

#[test]
fn fixed_repeat_executes_once_per_vm_transition() {
    let options =
        SymbolicOptions::new(32).with_stop_after_outputs(NonZeroUsize::new(1).expect("nonzero"));
    let path = execute_path(&verified("~> , +x3 ."), &[2], options).unwrap();

    assert_eq!(path.outputs[0].value, 5);
    assert_eq!(path.vm_steps, 6);
    assert_eq!(
        path.steps
            .iter()
            .filter(|step| step
                .cells
                .iter()
                .any(|cell| { cell.primary == Some(codegrid_model::PrimaryInstruction::Add) }))
            .count(),
        3
    );
    assert_eq!(
        path.termination,
        PathTermination::OutputLimitReached { limit: 1 }
    );
}

#[test]
fn clear_and_immediate_output_produce_constant_expressions() {
    let cleared = run("~> , ! .", &[77], 16);
    assert_eq!(cleared.outputs[0].value, 0);
    assert!(matches!(
        cleared.expressions[cleared.outputs[0].expression.index() as usize],
        ExpressionNode::ByteConstant { value: 0 }
    ));

    let immediate = run("~> .7", &[], 16);
    assert_eq!(immediate.outputs[0].value, 7);
    assert!(matches!(
        immediate.expressions[immediate.outputs[0].expression.index() as usize],
        ExpressionNode::ByteConstant { value: 7 }
    ));
}

#[test]
fn read_code_and_encode_expose_the_primary_instruction_value() {
    let path = run("~> +* % .", &[0], 16);

    assert_eq!(path.outputs[0].value, 43);
    assert!(matches!(
        path.expressions[path.outputs[0].expression.index() as usize],
        ExpressionNode::ByteConstant { value: 43 }
    ));
}

#[test]
fn compare_nand_and_shift_paths_build_their_byte_operations() {
    let compared = run("~> , ( , ?= .", &[7, 5], 32);
    assert_eq!(compared.outputs[0].value, 1);
    assert!(matches!(
        compared.expressions[compared.outputs[0].expression.index() as usize],
        ExpressionNode::IfThenElse { .. }
    ));

    let nanded = run("~> , ( , $& .", &[0x0f, 0xf0], 32);
    assert_eq!(nanded.outputs[0].value, 0xff);
    assert!(matches!(
        nanded.expressions[nanded.outputs[0].expression.index() as usize],
        ExpressionNode::Nand { .. }
    ));

    let shifted = run("~> , $< .", &[0x81], 32);
    assert_eq!(shifted.outputs[0].value, 2);
    assert!(matches!(
        shifted.expressions[shifted.outputs[0].expression.index() as usize],
        ExpressionNode::ShiftLeft { .. }
    ));
}

#[test]
fn function_calls_restore_symbolic_registers_along_with_vm_state() {
    let source = "@size 5x1\n@main\n~> , [0 . _\n@F0\n~> + ] _ _\n@end F0\n@end main";
    let path = run(source, &[7], 32);

    assert_eq!(path.outputs[0].value, 7);
    assert!(path.steps.iter().any(|step| {
        step.cells.iter().any(|cell| {
            cell.primary
                == Some(codegrid_model::PrimaryInstruction::Call(
                    codegrid_model::Slot::new(0).unwrap(),
                ))
        })
    }));
}

#[test]
fn folded_block_execution_updates_symbolic_register_state() {
    let source = "@size 5x1\n@main\n~> , $0 . _\n@end main\n@main.M0\n+ _ _ _ _\n@end M0";
    let path = run(source, &[7], 32);

    assert_eq!(path.outputs[0].value, 8);
    assert!(matches!(
        path.expressions[path.outputs[0].expression.index() as usize],
        ExpressionNode::Add { .. }
    ));
}

#[test]
fn symbolic_memory_uses_byte_array_store_and_select_nodes() {
    let source = "~> , ( , $) $( ) .";
    let path = run(source, &[7, 5], 32);

    assert_eq!(path.outputs[0].value, 12);
    assert!(path
        .expressions
        .iter()
        .any(|node| matches!(node, ExpressionNode::ArrayStore { .. })));
    assert!(path
        .expressions
        .iter()
        .any(|node| matches!(node, ExpressionNode::ArraySelect { .. })));
}

#[test]
fn page_changes_keep_symbolic_memory_spaces_separate() {
    let path = run("~> , ( , $) $+ $( ) .", &[7, 5], 32);

    assert_eq!(path.outputs[0].value, 5);
    assert!(path
        .expressions
        .iter()
        .any(|node| matches!(node, ExpressionNode::ArrayStore { .. })));
    assert!(path
        .expressions
        .iter()
        .any(|node| matches!(node, ExpressionNode::ArraySelect { .. })));
}

#[test]
fn static_unsupported_instructions_are_rejected_even_when_unreachable() {
    let program = verified("~> . ??");

    assert!(matches!(
        validate_supported(&program),
        Err(SymbolicError::UnsupportedInstruction { .. })
    ));
    assert!(matches!(
        execute_path(
            &program,
            &[0],
            SymbolicOptions::new(1).with_stop_after_outputs(NonZeroUsize::new(1).unwrap())
        ),
        Err(SymbolicError::UnsupportedInstruction { .. })
    ));
}

#[test]
fn dynamic_code_changes_are_exposed_in_neutral_trace() {
    let source = "@size 13x2\n@main\n~> , ( , ) } +* ! > ?0!= ?0v { .\n_ _ _ _ _ _ _ _ ^ _ ?0< _ _\n@end main";
    let path = run(source, &[0, 0], 128);

    assert_eq!(path.outputs[0].value, 0);
    assert!(path.steps.iter().any(|step| !step.code_changes.is_empty()));
}

#[test]
fn decode_and_write_code_keep_the_concrete_opcode_guard() {
    for source in ["~> , & % .", "~> , &= ."] {
        let path = run(source, &[43], 32);
        assert_eq!(path.outputs[0].value, 43);
        assert!(path.path_conditions.iter().any(|condition| {
            let node = &path.expressions[condition.index() as usize];
            matches!(
                node,
                ExpressionNode::Equal { left, right }
                    if matches!(
                        path.expressions[left.index() as usize],
                        ExpressionNode::Input { index: 0 }
                    ) && matches!(
                        path.expressions[right.index() as usize],
                        ExpressionNode::ByteConstant { value: 43 }
                    )
            )
        }));
    }
}

#[test]
fn empty_instruction_stack_write_code_is_a_noop() {
    let path = run("~> += { .", &[], 16);

    assert_eq!(path.outputs[0].value, 0);
    assert!(path.steps.iter().all(|step| step.code_changes.is_empty()));
}

#[test]
fn dynamic_random_generation_is_a_distinct_unsupported_path() {
    let source = "@size 28x2\n@main\n~> , ( , ) } +x9 +x9 +x9 +x9 +x9 +x9 +x9 +x9 +x9 +x9 +x9 +x9 +x9 +x9 & } > ?0!= ?0v { { .\n_ _ _ _ _ _ _ _ _ _ _ _ _ ^ _ ?0< _ _ _ _ _ _ _ _ _ _ _ _\n@end main";
    let path = run(source, &[0, 0], 256);

    assert!(matches!(
        path.termination,
        PathTermination::UnsupportedInstruction {
            instruction: codegrid_model::PrimaryInstruction::RandomDirection,
            ..
        }
    ));
}

#[test]
fn step_and_expression_resource_limits_remain_distinct() {
    let program = verified("@size 2x2\n@main\n~> v\n^ <\n@end main");
    let limited = execute_path(&program, &[], SymbolicOptions::new(5)).unwrap();
    assert_eq!(limited.termination, PathTermination::StepLimitReached);
    assert_eq!(limited.vm_steps, 5);

    let expression_limited = execute_path(
        &verified("~> , + ."),
        &[1],
        SymbolicOptions::new(32).with_max_expression_nodes(1),
    );
    assert_eq!(
        expression_limited,
        Err(SymbolicError::ResourceLimit(
            SymbolicResourceLimit::ExpressionNodes
        ))
    );
}

#[test]
fn affine_zero_countdown_loop_is_summarized_and_keeps_exact_steps() {
    let source = ", } , v\n_ . { ?0<\n_ _ _ -\n_ _ _ {\n_ _ _ +\n_ _ _ }";
    let options = || {
        SymbolicOptions::new(2000).with_stop_after_outputs(NonZeroUsize::new(1).expect("nonzero"))
    };
    for (count, expected_output, expected_steps) in [(2, 2, 19), (255, 255, 1537)] {
        let program = verified(source);
        let ordinary = execute_path(&program, &[0, count], options()).unwrap();
        let summarized = execute_path_with_options(
            &program,
            &[0, count],
            options(),
            SymbolicExecutionOptions::SUMMARY,
        )
        .unwrap();

        assert_eq!(ordinary.outputs[0].value, expected_output);
        assert_eq!(summarized.outputs[0].value, expected_output);
        assert_eq!(summarized.vm_steps, expected_steps);
        assert_eq!(summarized.vm_steps_executed, expected_steps);
        assert_eq!(summarized.steps.len(), 0);
        assert_eq!(summarized.loop_summaries.len(), 1);
        let summary = &summarized.loop_summaries[0];
        assert_eq!(summary.sample_iterations, count);
        assert_eq!(summary.steps_per_iteration, 6);
        assert_eq!(summary.covered_vm_steps, u64::from(count) * 6);
        assert_eq!(summary.counter_register, 1);
        assert_eq!(summary.counter_delta, -1);
        assert!(summary.register_deltas.contains(&crate::RegisterDelta {
            register: 0,
            delta: 1,
        }));
        assert_eq!(summarized.summarized_vm_steps, u64::from(count) * 6);
        assert!(summarized.path_conditions.len() < ordinary.path_conditions.len());
        assert!(matches!(
            summarized.expressions[summarized.outputs[0].expression.index() as usize],
            ExpressionNode::Add { .. }
        ));
    }
}

#[test]
fn affine_loop_summary_requires_two_iterations_and_falls_back_at_zero_or_one() {
    let source = ", } , v\n_ . { ?0<\n_ _ _ -\n_ _ _ {\n_ _ _ +\n_ _ _ }";
    for count in [0, 1] {
        let path = execute_path_with_options(
            &verified(source),
            &[0, count],
            SymbolicOptions::new(32)
                .with_stop_after_outputs(NonZeroUsize::new(1).expect("nonzero")),
            SymbolicExecutionOptions::SUMMARY,
        )
        .unwrap();
        assert!(path.loop_summaries.is_empty());
        assert_eq!(path.vm_steps, 7 + 6 * u64::from(count));
    }
}

#[test]
fn rejected_affine_summary_preserves_the_original_guards_and_outputs() {
    let source = ", } , v\n_ . { ?0<\n_ _ _ -\n_ _ _ {\n_ _ _ +\n_ _ _ }";
    for max_steps in [19, 20] {
        let options = || {
            SymbolicOptions::new(max_steps)
                .with_stop_after_outputs(NonZeroUsize::new(1).expect("nonzero"))
        };
        let detailed = execute_path(&verified(source), &[0, 2], options()).unwrap();
        let summary = execute_path_with_options(
            &verified(source),
            &[0, 2],
            options(),
            SymbolicExecutionOptions::SUMMARY,
        )
        .unwrap();
        assert!(summary.loop_summaries.is_empty());
        assert_eq!(summary.path_conditions, detailed.path_conditions);
        assert_eq!(summary.outputs, detailed.outputs);
        assert_eq!(summary.expressions, detailed.expressions);
        assert_eq!(summary.vm_steps, 19);
    }
}

#[test]
fn affine_summary_evaluates_all_byte_pairs_and_exact_logical_steps() {
    let source = ", } , v\n_ . { ?0<\n_ _ _ -\n_ _ _ {\n_ _ _ +\n_ _ _ }";
    let options =
        SymbolicOptions::new(2000).with_stop_after_outputs(NonZeroUsize::new(1).expect("nonzero"));
    let path = execute_path_with_options(
        &verified(source),
        &[0, 255],
        options,
        SymbolicExecutionOptions::SUMMARY,
    )
    .unwrap();
    assert_eq!(path.loop_summaries.len(), 1);
    assert!(path.expressions.len() < 32);
    for a in 0..=u8::MAX {
        for b in 0..=u8::MAX {
            let evaluated = path.evaluate(&[a, b]).unwrap();
            assert!(evaluated.path_conditions_match);
            assert!(evaluated.full_input_family_proven);
            assert_eq!(evaluated.outputs, [a.wrapping_add(b)]);
            assert_eq!(evaluated.logical_vm_steps, 7 + 6 * u64::from(b));
        }
    }
}

#[test]
fn affine_summary_respects_exact_step_limit_and_wrapping_output() {
    let source = ", } , v\n_ . { ?0<\n_ _ _ -\n_ _ _ {\n_ _ _ +\n_ _ _ }";
    let with_output_limit = |steps| {
        SymbolicOptions::new(steps).with_stop_after_outputs(NonZeroUsize::new(1).expect("nonzero"))
    };
    let short = execute_path_with_options(
        &verified(source),
        &[0, 255],
        with_output_limit(1536),
        SymbolicExecutionOptions::SUMMARY,
    )
    .unwrap();
    assert_eq!(short.termination, PathTermination::StepLimitReached);
    assert!(short.outputs.is_empty());
    assert!(short.loop_summaries.is_empty());
    assert_eq!(short.vm_steps, 1536);

    let exact = execute_path_with_options(
        &verified(source),
        &[0, 255],
        with_output_limit(1537),
        SymbolicExecutionOptions::SUMMARY,
    )
    .unwrap();
    assert_eq!(exact.outputs[0].value, 255);
    assert_eq!(exact.vm_steps, 1537);
    assert_eq!(exact.loop_summaries.len(), 1);
    for (a, b, expected) in [(0, 0, 0), (255, 1, 0), (255, 255, 254)] {
        let evaluated = exact.evaluate(&[a, b]).unwrap();
        assert!(evaluated.full_input_family_proven);
        assert_eq!(evaluated.outputs, [expected]);
        assert_eq!(evaluated.logical_vm_steps, 7 + 6 * u64::from(b));
        assert_eq!(evaluated.final_registers[0], expected);
        assert_eq!(evaluated.final_registers[1], 0);
        assert!(!evaluated.final_flag);
        assert_eq!(evaluated.final_register_pointer, 0);
    }
}

#[test]
fn affine_summary_rejects_internal_data_and_flag_conditions() {
    for source in [
        ", } , v\n_ . { ?0<\n_ _ _ -\n_ _ _ {\n_ _ _ ?0+\n_ _ _ }",
        ", } , v\n_ . { ?0<\n_ _ _ -\n_ _ _ {\n_ _ _ ?!+\n_ _ _ }",
    ] {
        let path = execute_path_with_options(
            &verified(source),
            &[0, 2],
            SymbolicOptions::new(64)
                .with_stop_after_outputs(NonZeroUsize::new(1).expect("nonzero")),
            SymbolicExecutionOptions::SUMMARY,
        )
        .unwrap();
        assert!(path.loop_summaries.is_empty());
    }
}

#[test]
fn affine_summary_rejects_ambiguous_register_expression_aliases() {
    let final_expression = crate::ByteExpr(3);
    let common = [final_expression; 10];
    let mut generalized = [crate::ByteExpr(4); 10];
    generalized[7] = crate::ByteExpr(5);
    assert!(super::execute::register_replacements(common, generalized).is_none());

    generalized[7] = crate::ByteExpr(4);
    assert!(super::execute::register_replacements(common, generalized).is_some());
}

#[test]
fn trace_range_replay_is_exact_and_rejects_out_of_range_requests() {
    let program = verified("~> , + . ;");
    let options =
        SymbolicOptions::new(16).with_stop_after_outputs(NonZeroUsize::new(1).expect("nonzero"));
    let full = execute_path(&program, &[4], options).unwrap();
    let range = replay_trace_range(&program, &[4], options, 1..3).unwrap();
    assert_eq!(range.steps, full.steps[1..3]);
    assert_eq!(range.vm_steps, full.vm_steps);
    assert_eq!(range.outputs, full.outputs);
    assert!(matches!(
        replay_trace_range(&program, &[4], options, 0..99),
        Err(SymbolicError::TraceRangeUnavailable { .. })
    ));
}
