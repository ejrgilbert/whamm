//! Intrinsics emit logic

use crate::emitter::memory_allocator::{EmitMode, PtrSource};
use crate::emitter::utils::{emit_expr, EmitCtx};
use crate::emitter::InjectStrategy;
use crate::parser::types::{CallKind, DataType, Definition, Expr, NumLit, Value};
use crate::verifier::types::Record;
use wirm::ir::id::{LocalID, MemoryID};
use wirm::ir::types::{BlockType, DataType as WirmType};
use wirm::module_builder::AddLocal;
use wirm::opcode::{MacroOpcode, Opcode};
use wirm::wasmparser::{MemArg, MemArgTarget};

/// Emit a global builtin that survived the fold pass.
pub(crate) fn emit_intrinsic<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    target_fn_name: String,
    args: &[Expr],
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    match target_fn_name.as_str() {
        "dup_at" | "alt_call_by_name" | "alt_call_by_id" | "drop_args" => {
            unreachable!("static function call should already be handled: {target_fn_name}")
        }
        "active_data_start" | "active_data_len" | "page_size"
            if matches!(strategy, InjectStrategy::Wei) =>
        {
            unimplemented!("`{target_fn_name}` is not yet supported under `wei`")
        }
        "active_data_start" | "active_data_len" => {
            unreachable!(
                "{target_fn_name} should have been folded to a u32 constant by ExprFolder \
                 during the pre-emit fold pass"
            )
        }
        "memcpy" => handle_memcpy(args, strategy, injector, ctx),
        "mem_size" => handle_mem_size(args, injector, ctx),
        "write_str" => handle_write_str(args, strategy, injector, ctx),
        "read_str" => handle_read_str(args, strategy, injector, ctx),
        "resolve_funcref" => handle_resolve_funcref(args, strategy, injector, ctx),
        _ => {
            unreachable!(
                "{} Could not find handler for static function with name: {}",
                ctx.err_msg, target_fn_name
            );
        }
    }
}

fn handle_memcpy<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    args: &[Expr],
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    // usage: `memcpy(src_mem: u32, src_ptr: u32, dst_mem: u32, dst_ptr: u32, len: u32) -> ()`
    let src_mem = args[0]
        .get_primitive_u32()
        .unwrap_or_else(|| unreachable!());
    let dst_mem = args[2]
        .get_primitive_u32()
        .unwrap_or_else(|| unreachable!());

    let src_ptr = args[1].clone();
    let dst_ptr = args[3].clone();
    let src_len = args[4].clone();

    ctx.mem_allocator.mem_cpy(
        src_mem,
        &mut PtrSource::Expr(src_ptr),
        &mut PtrSource::Expr(src_len),
        dst_mem,
        &mut PtrSource::Expr(dst_ptr),
        EmitMode::WithCtx { ctx, strategy },
        injector,
    );
    true
}

fn handle_mem_size<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    args: &[Expr],
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    let Some(target_mem) = args[0].get_primitive_u32() else {
        ctx.err.add_internal_error(
            "mem_size reached emit with a non-constant memory index",
            args[0].loc(),
        );
        return false;
    };

    injector.memory_size(MemoryID(target_mem));
    true
}

fn handle_resolve_funcref<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    args: &[Expr],
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    // args: (target_funcref: funcref, table_entry_idx: i32)
    // Emit the funcref argument (for side effects), then drop it.
    let mut is_success = emit_expr(args.first().unwrap(), None, strategy, injector, ctx);
    injector.drop();

    // Emit the table_entry_idx argument — this puts the entry index on the stack.
    is_success &= emit_expr(args.get(1).unwrap(), None, strategy, injector, ctx);

    let mem_id = ctx.mem_allocator.mem_id;

    // Look up the shadow base offset and shadow size (set by derive_target_funcref
    // for this call_indirect's table).
    let base_offset = match ctx.table.lookup_var("__funcref_lookup_base", false) {
        Some(Record::Var {
            value:
                Some(Value::Number {
                    val: NumLit::U32 { val },
                    ..
                }),
            ..
        }) => *val,
        _ => {
            ctx.err.add_instr_error(
                "resolve_funcref: funcref shadow table not initialized. \
                 This function can only be used in call_indirect/return_call_indirect probes.",
            );
            return false;
        }
    };
    let shadow_size = match ctx.table.lookup_var("__funcref_shadow_size", false) {
        Some(Record::Var {
            value:
                Some(Value::Number {
                    val: NumLit::U32 { val },
                    ..
                }),
            ..
        }) => *val,
        _ => {
            ctx.err
                .add_instr_error("resolve_funcref: funcref shadow size not initialized.");
            return false;
        }
    };

    // Bounds-check, then read. Emit roughly:
    //   local.tee $idx
    //   i32.const shadow_size
    //   i32.lt_u
    //   if (result i32)
    //     local.get $idx
    //     i32.const 4
    //     i32.mul
    //     i32.const base_offset
    //     i32.add
    //     i32.load (mem)
    //   else
    //     i32.const -1
    //   end
    //
    // Out-of-bounds resolves to -1, matching the "observable approximation"
    // contract (e.g. when `table.grow` extends the table past our shadow).
    let idx_local = injector.add_local(WirmType::I32);
    injector.local_tee(idx_local);
    injector.i32_const(shadow_size as i32);
    injector.i32_lt_u();
    injector.if_stmt(BlockType::Type(WirmType::I32));
    injector.local_get(idx_local);
    injector.i32_const(4);
    injector.i32_mul();
    injector.u32_const(base_offset);
    injector.i32_add();
    injector.i32_load(MemArg {
        align: 2,
        max_align: 0,
        offset: 0,
        target: MemArgTarget::Memory(mem_id),
        ordering: None,
    });
    injector.else_stmt();
    injector.i32_const(crate::emitter::rewriting::visiting_emitter::UNKNOWN_FID);
    injector.end();

    is_success
}

fn handle_write_str<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    args: &[Expr],
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    // usage: `write_str(target_mem: u32, ptr: i32, s: str) -> ()`
    let target_mem = args[0]
        .get_primitive_u32()
        .unwrap_or_else(|| unreachable!());

    // handle the string parameter
    emit_expr(&args[2], None, strategy, injector, ctx);
    let str_len = LocalID(ctx.locals_tracker.use_local(WirmType::I32, injector));
    injector.local_set(str_len);
    let str_ptr = LocalID(ctx.locals_tracker.use_local(WirmType::I32, injector));
    injector.local_set(str_ptr);
    let dst_ptr = args[1].clone();

    ctx.mem_allocator.mem_cpy(
        ctx.mem_allocator.mem_id,
        &mut PtrSource::Local(str_ptr),
        &mut PtrSource::Local(str_len),
        target_mem,
        &mut PtrSource::Expr(dst_ptr),
        EmitMode::WithCtx { ctx, strategy },
        injector,
    );
    true
}

fn handle_read_str<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    args: &[Expr],
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    // usage: `read_str(src_mem: u32, ptr: i32, l: u32) -> ()`
    let src_mem = args[0]
        .get_primitive_u32()
        .unwrap_or_else(|| unreachable!());

    let str_ptr = LocalID(ctx.locals_tracker.use_local(WirmType::I32, injector));
    emit_expr(&args[1], None, strategy, injector, ctx);
    injector.local_set(str_ptr);

    let str_len = LocalID(ctx.locals_tracker.use_local(WirmType::I32, injector));
    emit_expr(&args[2], None, strategy, injector, ctx);
    injector.local_set(str_len);

    let dst_ptr = ctx.mem_allocator.mem_tracker_global;
    ctx.mem_allocator.copy_to_mem_global_ptr(
        src_mem,
        str_ptr,
        str_len,
        ctx.mem_allocator.mem_id,
        dst_ptr,
        EmitMode::WithCtx { ctx, strategy },
        injector,
    );

    // return the string's (ptr, len)
    injector
        .global_get(dst_ptr)
        .local_get(str_len)
        .i32_sub()
        .local_get(str_len);

    true
}

// ============================================
// ==== `str` / `bytes` method lowering ====
// ============================================

pub(crate) fn handle_type_utils_call<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    target_var_name: &str,
    target_var_ty: &DataType,
    target_var_def: Definition,
    target_fn_name: String,
    args: &[Expr],
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    match target_var_ty {
        DataType::Str => handle_type_utils_string(
            target_var_name,
            target_var_def,
            target_fn_name,
            args,
            strategy,
            injector,
            ctx,
        ),
        DataType::Bytes => handle_type_utils_bytes(
            target_var_name,
            target_var_def,
            target_fn_name,
            strategy,
            injector,
            ctx,
        ),
        _ => unreachable!("unhandled type utils variant: {:?}", target_var_ty),
    }
}
fn handle_type_utils_bytes<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    target_var_name: &str,
    target_var_def: Definition,
    target_fn_name: String,
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    let target = Expr::VarId {
        name: target_var_name.to_string(),
        definition: target_var_def,
        loc: None,
    };
    match target_fn_name.as_str() {
        "addr" => StrEmit::addr_of(&target, strategy, injector, ctx),
        "len" => StrEmit::len_dynamic(&target, strategy, injector, ctx),
        _ => {
            unreachable!(
                "{} Could not find handler for bytes utility function with name: {}",
                ctx.err_msg, target_fn_name
            );
        }
    }
}
fn handle_type_utils_string<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    target_var_name: &str,
    target_var_def: Definition,
    target_fn_name: String,
    args: &[Expr],
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    let target = Expr::VarId {
        name: target_var_name.to_string(),
        definition: target_var_def,
        loc: None,
    };
    match target_fn_name.as_str() {
        "addr" => StrEmit::addr_of(&target, strategy, injector, ctx),
        "len" => StrEmit::len_dynamic(&target, strategy, injector, ctx),
        "starts_with" => StrEmit::starts_with_dynamic(&target, args, strategy, injector, ctx),
        "ends_with" => StrEmit::ends_with_dynamic(&target, args, strategy, injector, ctx),
        "contains" => StrEmit::contains_dynamic(&target, args, strategy, injector, ctx),
        _ => {
            unreachable!(
                "{} Could not find handler for static function with name: {}",
                ctx.err_msg, target_fn_name
            );
        }
    }
}

/// Injectors for the `str`/`bytes` methods
struct StrEmit;
impl StrEmit {
    fn addr_of<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
        target: &Expr,
        strategy: InjectStrategy,
        injector: &mut T,
        ctx: &mut EmitCtx,
    ) -> bool {
        // handle the string parameter
        emit_expr(target, None, strategy, injector, ctx);
        injector.drop(); // I don't care about the len pointer, just the addr!

        true
    }
    fn len_dynamic<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
        target: &Expr,
        strategy: InjectStrategy,
        injector: &mut T,
        ctx: &mut EmitCtx,
    ) -> bool {
        // handle the string parameter
        emit_expr(target, None, strategy, injector, ctx);
        let str_len = LocalID(ctx.locals_tracker.use_local(WirmType::I32, injector));
        injector.local_set(str_len);
        injector.drop(); // I don't care about the addr pointer, just the len!

        injector.local_get(str_len); // bring back up the string len value to ToS
        true
    }

    fn starts_with_dynamic<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
        target: &Expr,
        args: &[Expr],
        strategy: InjectStrategy,
        injector: &mut T,
        ctx: &mut EmitCtx,
    ) -> bool {
        let prefix = &args[0];

        // str0_addr = var.addr()
        Self::addr_of(target, strategy, injector, ctx);

        // str0_len = prefix.len()
        Self::len_dynamic(prefix, strategy, injector, ctx);

        // (str1_addr, str1_len)
        emit_expr(prefix, None, strategy, injector, ctx);

        emit_strcmp_call(strategy, injector, ctx)
    }

    fn ends_with_dynamic<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
        target: &Expr,
        args: &[Expr],
        strategy: InjectStrategy,
        injector: &mut T,
        ctx: &mut EmitCtx,
    ) -> bool {
        let suffix = &args[0];

        // str0_addr = (var.addr() + (var.len() - 1)) - (suffix.len() - 1)
        Self::addr_of(target, strategy, injector, ctx);
        Self::len_dynamic(target, strategy, injector, ctx);
        injector.i32_const(1).i32_sub().i32_add();
        Self::len_dynamic(suffix, strategy, injector, ctx);
        injector.i32_const(1).i32_sub().i32_sub();

        // str0_len = suffix.len()
        Self::len_dynamic(suffix, strategy, injector, ctx);

        // (str1_addr, str1_len)
        emit_expr(suffix, None, strategy, injector, ctx);

        emit_strcmp_call(strategy, injector, ctx)
    }

    fn contains_dynamic<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
        target: &Expr,
        args: &[Expr],
        strategy: InjectStrategy,
        injector: &mut T,
        ctx: &mut EmitCtx,
    ) -> bool {
        let needle = &args[0];

        // Push (hs_addr, hs_len, nd_addr, nd_len) onto the stack and call $strcontains.
        // Using a proper function call avoids inlining `return` instructions that would
        // exit the enclosing probe function rather than just this helper.

        // (hs_addr, hs_len)
        emit_expr(target, None, strategy, injector, ctx);
        // (nd_addr, nd_len)
        emit_expr(needle, None, strategy, injector, ctx);

        emit_helper_call("strcontains", strategy, injector, ctx);
        true
    }
}

/// Emit a call to the `strcmp` helper fn (operands already on the stack).
fn emit_strcmp_call<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    emit_helper_call("strcmp", strategy, injector, ctx)
}

fn emit_helper_call<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    name: &str,
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    emit_expr(
        &Expr::Call {
            fn_target: Box::new(Expr::VarId {
                name: name.to_string(),
                definition: Definition::CompilerDynamic,
                loc: None,
            }),
            args: vec![],
            kind: CallKind::Intrinsic {
                name: name.to_string(),
            },
            loc: None,
        },
        None,
        strategy,
        injector,
        ctx,
    )
}
