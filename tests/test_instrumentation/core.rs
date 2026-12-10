use crate::test_instrumentation::helper::{
    run_basic_instrumentation, run_core_suite, run_on_wasmtime, run_script, run_whamm,
    setup_fault_injection, setup_numerics_monitors, setup_replay, setup_tests,
    setup_wizard_monitors, DEFAULT_CORE_LIB_PATH, DEFAULT_DEFS_PATH,
};
use crate::util::setup_logger;
use anyhow::Result;
use std::fs;
use whamm::api::utils::validate_wasm_file;
use wirm::Module;

const APP_WASM_PATH: &str = "tests/apps/core_suite/handwritten/basic.wasm";

/// This test just confirms that a wasm module can be instrumented with the preconfigured
/// scripts without errors occurring.
#[test]
fn instrument_dfinity_with_fault_injection() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_fault_injection("dfinity");
    assert!(!processed_scripts.is_empty());

    let wasm_path = "tests/apps/dfinity/users.wasm";
    let wasm = fs::read(wasm_path).unwrap();

    for (script_path, ..) in processed_scripts {
        let mut module_to_instrument = Module::parse(&wasm, true, true).unwrap();
        run_script(
            &script_path,
            wasm_path,
            &mut module_to_instrument,
            vec![],
            None,
            false,
        )?;
    }
    Ok(())
}

#[test]
fn instrument_handwritten_wasm_call() {
    setup_logger();
    let original_wat_path = "tests/apps/core_suite/handwritten/add.wat";
    let original_wasm_path = "tests/apps/core_suite/handwritten/add.wasm";
    let monitor_path = "tests/scripts/instr.mm";
    let instrumented_wasm_path = "output/tests/integration-handwritten_add.wasm";

    run_basic_instrumentation(
        original_wat_path,
        original_wasm_path,
        monitor_path,
        instrumented_wasm_path,
    );
}

#[test]
fn instrument_app_bytes() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/app_bytes");
    assert!(!processed_scripts.is_empty());
    run_core_suite("app_bytes", processed_scripts, true, false)
}

#[test]
fn instrument_frame_vars() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/frame_vars");
    assert!(!processed_scripts.is_empty());
    // `frame` vars not implemented in wei yet
    run_core_suite("frame_vars", processed_scripts, true, false)
}

#[test]
fn instrument_with_lexical_scope_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/lexical_scope");
    assert!(!processed_scripts.is_empty());
    run_core_suite("lexical_scope", processed_scripts, true, true)
}

#[test]
fn instrument_no_matches() {
    setup_logger();
    let original_wat_path = "tests/apps/core_suite/handwritten/no_matched_events.wat";
    let original_wasm_path = "tests/apps/core_suite/handwritten/no_matched_events.wasm";
    let monitor_path = "tests/scripts/instr.mm";
    let instrumented_wasm_path = "output/tests/integration-no_matched_events.wasm";

    run_basic_instrumentation(
        original_wat_path,
        original_wasm_path,
        monitor_path,
        instrumented_wasm_path,
    );
}

#[test]
fn instrument_control_flow() {
    setup_logger();

    let monitor_path = "tests/scripts/instr.mm";
    let original_wasm_path = "tests/apps/core_suite/rust/cf.wasm";
    let instrumented_wasm_path = "output/tests/integration-control_flow.wasm";

    run_whamm(
        original_wasm_path,
        monitor_path,
        instrumented_wasm_path,
        DEFAULT_DEFS_PATH,
        DEFAULT_CORE_LIB_PATH,
    );
    validate_wasm_file(instrumented_wasm_path);
}

/// A trap in a callee (`unreachable`) must still flush the report: the flush is
/// injected before the unconditional trap, so data collected before the trap is not
/// lost even though the program terminates abnormally. This case cannot use the
/// core-suite runner because that asserts the instrumented app exits successfully.
#[test]
fn flush_runs_before_trap_in_callee() {
    setup_logger();
    let original_wasm_path = "tests/apps/core_suite/handwritten/callee-trap.wasm";
    let monitor_path = "tests/scripts/trap/callee-trap.mm";
    let instrumented_wasm_path = "output/tests/integration-callee-trap.wasm";

    run_whamm(
        original_wasm_path,
        monitor_path,
        instrumented_wasm_path,
        DEFAULT_DEFS_PATH,
        DEFAULT_CORE_LIB_PATH,
    );

    let run = run_on_wasmtime(
        instrumented_wasm_path,
        &[(
            "whamm_core".to_string(),
            "tests/libs/whamm_core.wasm".to_string(),
        )],
    )
    .expect("failed to run on wasmtime");

    // The program traps in the callee, so it does not exit successfully...
    assert!(
        !run.success,
        "expected the callee trap to terminate with a non-zero code"
    );
    // ...but the report was flushed before the trap: the single `drop` was counted.
    let stdout = String::from_utf8(run.stdout).unwrap();
    assert_eq!(
        stdout.trim(),
        "1",
        "expected flushed report `1` before the trap, got: {stdout:?}"
    );
}

#[test]
fn instrument_deep_predicate() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/deep-predicate");
    assert!(!processed_scripts.is_empty());

    run_core_suite("deep-predicate", processed_scripts, true, true)
}

#[test]
fn instrument_wildcard_opcode_warns_on_uncovered() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/wildcard_opcode");
    assert!(!processed_scripts.is_empty());

    run_core_suite("wildcard_opcode", processed_scripts, true, false)
}

#[test]
fn instrument_check_erroring() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/check_erroring");
    assert!(!processed_scripts.is_empty());

    run_core_suite("check_erroring", processed_scripts, true, false)
}

#[test]
fn instrument_spin_with_fault_injection() {
    setup_logger();
    let processed_scripts = setup_fault_injection("spin");
    // TODO -- change this when you've supported this monitor type
    assert_eq!(processed_scripts.len(), 0);
}

#[test]
fn instrument_with_wizard_monitors() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_wizard_monitors();
    assert!(!processed_scripts.is_empty());

    let wasm = fs::read(APP_WASM_PATH).unwrap();
    for (script_path, ..) in processed_scripts {
        let mut module_to_instrument = Module::parse(&wasm, true, true).unwrap();
        run_script(
            &script_path,
            APP_WASM_PATH,
            &mut module_to_instrument,
            vec![],
            None,
            false,
        )?;
    }
    Ok(())
}

#[test]
fn instrument_with_replay() {
    setup_logger();
    let processed_scripts = setup_replay();
    // TODO -- change this when you've supported this monitor type
    assert_eq!(processed_scripts.len(), 0);
}

#[test]
fn instrument_with_numerics_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_numerics_monitors();
    assert!(!processed_scripts.is_empty());

    run_core_suite("numerics", processed_scripts, true, true)
}

#[test]
fn instrument_with_branch_monitor_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/branch-monitor");
    assert!(!processed_scripts.is_empty());

    // TODO -- fix wei side (THEN merge with below test)
    //   - pull `fname`, `targets`, `num_targets`, `default_target`
    run_core_suite("branch-monitor", processed_scripts, true, true)
}
#[test]
fn instrument_with_branch_monitor_rewriting_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/branch-monitor_rewriting");
    assert!(!processed_scripts.is_empty());

    run_core_suite("branch-monitor_rewriting", processed_scripts, true, false)
}
#[test]
fn instrument_with_bytecode_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/bytecode");
    assert!(!processed_scripts.is_empty());

    run_core_suite("bytecode", processed_scripts, true, true)
}
#[test]
fn instrument_with_opidx_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/opidx");
    assert!(!processed_scripts.is_empty());

    // TODO: Get opidx working on wei
    run_core_suite("opidx", processed_scripts, true, false)
}
#[test]
fn instrument_with_report_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/report");
    assert!(!processed_scripts.is_empty());

    run_core_suite("report", processed_scripts, true, true)
}
#[test]
fn instrument_with_probe_arg_types_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/probe-arg-types");
    assert!(!processed_scripts.is_empty());

    // TODO -- support pulling fname on Wizard target!
    run_core_suite("probe-arg-types", processed_scripts, true, false)
}
#[test]
fn instrument_with_overlap_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/overlap");
    assert!(!processed_scripts.is_empty());

    run_core_suite("overlap", processed_scripts, true, true)
}

#[test]
fn instrument_with_init_state_locals_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/init-state-locals");
    assert!(!processed_scripts.is_empty());

    // only run on rewriting since this is a loooong regression test
    run_core_suite("init-state-locals", processed_scripts, true, false)
}
#[test]
fn instrument_with_load_and_call_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/load-and-call");
    assert!(!processed_scripts.is_empty());

    // res0 isn't available in wei yet
    run_core_suite("load-and-call", processed_scripts, true, false)
}
#[test]
fn instrument_with_local_n_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/localN");
    assert!(!processed_scripts.is_empty());

    run_core_suite("localN", processed_scripts, true, true)
}
#[test]
fn instrument_with_res0_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/res0");
    assert!(!processed_scripts.is_empty());

    // TODO -- make this work with Wizard!
    run_core_suite("res0", processed_scripts, true, false)
}
#[test]
fn instrument_with_res_n_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/resN");
    assert!(!processed_scripts.is_empty());

    // TODO -- make this work with Wizard!
    run_core_suite("resN", processed_scripts, true, false)
}
#[test]
fn instrument_with_at_init_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/@init");
    assert!(!processed_scripts.is_empty());

    run_core_suite("at_init", processed_scripts, true, true)
}
#[test]
fn instrument_with_at_static_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/@static");
    assert!(!processed_scripts.is_empty());

    run_core_suite("at_static", processed_scripts, true, true)
}

#[test]
fn instrument_with_calls_monitor_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/calls-monitor");
    assert!(!processed_scripts.is_empty());

    // TODO -- fix wei side (THEN merge with below test)
    //   - pull `fname`
    run_core_suite("calls-monitor", processed_scripts, true, true)
}
#[test]
fn instrument_with_calls_monitor_rewriting_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/calls-monitor_rewriting");
    assert!(!processed_scripts.is_empty());

    run_core_suite("calls-monitor_rewriting", processed_scripts, true, false)
}
#[test]
fn instrument_with_call_indirect_funcref_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/call-indirect-funcref");
    assert!(!processed_scripts.is_empty());

    run_core_suite("call-indirect-funcref", processed_scripts, true, false)
}
#[test]
fn instrument_with_strings_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/strings");
    assert!(!processed_scripts.is_empty());

    run_core_suite("strings", processed_scripts, true, true)
}
#[test]
fn instrument_with_bulk_mem_ops_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/bulk-mem-ops");
    assert!(!processed_scripts.is_empty());

    // TODO need to get dup_at working on `wei`
    run_core_suite("bulk-mem-ops", processed_scripts, true, false)
}
#[test]
fn instrument_with_data_init_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/data-init");
    assert!(!processed_scripts.is_empty());

    // TODO: need to get requested globals working on `wei`
    run_core_suite("data-init", processed_scripts, true, false)
}
#[test]
fn instrument_with_memcpy_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/memcpy");
    assert!(!processed_scripts.is_empty());

    run_core_suite("memcpy", processed_scripts, true, true)
}

#[test]
fn instrument_with_memsize_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/memsize");
    assert!(!processed_scripts.is_empty());

    // TODO: Support these things in wei
    run_core_suite("memsize", processed_scripts, true, false)
}

#[test]
fn instrument_mem_builtins_invalid_id() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/mem_builtins-invalid_id");
    assert!(!processed_scripts.is_empty());

    run_core_suite("mem_builtins-invalid_id", processed_scripts, true, false)
}

#[test]
fn instrument_with_mem_grow_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/grow-failed");
    assert!(!processed_scripts.is_empty());

    // TODO: need to get `res0` working on `wei`
    run_core_suite("grow-failed", processed_scripts, true, false)
}
#[test]
fn instrument_with_libs_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/libs");
    assert!(!processed_scripts.is_empty());

    run_core_suite("libs", processed_scripts, true, true)
}
#[test]
fn instrument_with_order_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/ordering");
    assert!(!processed_scripts.is_empty());

    run_core_suite("ordering", processed_scripts, true, true)
}
#[test]
fn instrument_with_tuples_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/tuples");
    assert!(!processed_scripts.is_empty());

    run_core_suite("tuples", processed_scripts, true, true)
}
#[test]
fn instrument_with_type_bounds_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/type-bounds");
    assert!(!processed_scripts.is_empty());

    run_core_suite("type-bounds", processed_scripts, true, true)
}

#[test]
fn instrument_with_polymorphism_scripts() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/polymorphism");
    assert!(!processed_scripts.is_empty());

    run_core_suite("polymorphism", processed_scripts, true, true)
}

#[test]
fn instrument_alt_mode_legality() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/alt_mode_legality");
    assert!(!processed_scripts.is_empty());

    // TODO: alt on the wei target.
    run_core_suite("alt_mode_legality", processed_scripts, true, false)
}

#[test]
fn instrument_arity_checks() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/arity_checks");
    assert!(!processed_scripts.is_empty());

    run_core_suite("arity_checks", processed_scripts, true, false)
}

#[test]
fn instrument_back_edge() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/back_edge");
    assert!(!processed_scripts.is_empty());

    run_core_suite("back_edge", processed_scripts, true, true)
}

#[test]
fn instrument_bool_ops() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/bool-ops");
    assert!(!processed_scripts.is_empty());

    run_core_suite("bool-ops", processed_scripts, true, true)
}

#[test]
fn instrument_intrinsic_errors() -> Result<()> {
    setup_logger();
    let processed_scripts = setup_tests("core_suite/intrinsic-errors");
    assert!(!processed_scripts.is_empty());

    run_core_suite("intrinsic-errors", processed_scripts, true, true)
}

#[test]
#[should_panic(expected = "block-structured `alt` guarded by a runtime predicate")]
fn block_alt_with_predicate_is_unimplemented() {
    setup_logger();
    let app_bytes =
        wat::parse_str("(module (func (export \"_start\") (block)))").expect("assemble app wat");
    let core_lib = whamm::api::load_core_lib_from_path(std::path::Path::new(DEFAULT_CORE_LIB_PATH))
        .expect("core lib");
    let defs = whamm::api::load_defs_from_path(std::path::Path::new(DEFAULT_DEFS_PATH));
    let user_libs = whamm::api::parse_user_libs(vec![]).expect("user libs");

    let mut module = Module::parse(&app_bytes, true, true).expect("parse app");
    let _ = whamm::api::instrument::instrument_module_with_rewriting(
        &mut module,
        "report var a: i32;  wasm:opcode:block:alt / a == 0 / { }"
            .as_bytes()
            .to_vec(),
        user_libs,
        Some(core_lib),
        Some(defs),
    );
}
