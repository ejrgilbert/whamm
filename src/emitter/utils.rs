#![allow(clippy::too_many_arguments)]
use crate::common::error::ErrorGen;
use crate::common::instr::whamm_inserted_name;
use crate::emitter::locals_tracker::LocalsTracker;
use crate::emitter::memory_allocator::{EmitMode, MemoryAllocator, PtrSource};
use crate::emitter::tag_handler::get_tag_for;
use crate::emitter::InjectStrategy;
use crate::generator::ast::Probe;
use crate::lang_features::libraries::core::maps::map_adapter::{MapLibAdapter, MAP_LIB_MEM_OFFSET};
use crate::lang_features::libraries::core::utils::utils_adapter::UtilsAdapter;
use crate::lang_features::intrinsics::strings::StringUtils;
use crate::parser::intrinsics;
use crate::parser::types::{
    BinOp, Block, CallKind, DataType, Definition, Expr, Location, NumLit, Statement, UnOp, Value,
};
use crate::verifier::types::{
    line_col_from_loc, FoldClass, Record, SymbolTable, ValueLiveness, VarAddr,
};
use wirm::ir::function::FunctionBuilder;
use wirm::ir::id::{FunctionID, GlobalID, LocalID, MemoryID};
use wirm::ir::module::module_types::{AbstractHeapType, HeapType};
use wirm::ir::types::{BlockType, DataType as WirmType, InitExpr, Value as WirmValue};
use wirm::module_builder::AddLocal;
use wirm::opcode::{MacroOpcode, Opcode};
use wirm::wasmparser::{MemArg, MemArgTarget};
use wirm::{InitInstr, Module};
// ==================================================================
// ================ Emitter Helper Functions ========================
// - Necessary to extract common logic between Emitter and InstrumentationVisitor.
// - Can't pass an Emitter instance to InstrumentationVisitor due to Rust not
// - allowing nested references to a common mutable object. So I can't pass the
// - Emitter to the InstrumentationVisitor since I must iterate over Emitter.app_wasm
// - with a construction of InstrumentationVisitor inside that loop.
// ==================================================================
// ==================================================================

pub struct EmitCtx<'a> {
    table: &'a mut SymbolTable,
    pub(crate) mem_allocator: &'a MemoryAllocator,
    pub(crate) locals_tracker: &'a mut LocalsTracker,
    in_map_op: bool,
    utils_adapter: &'a mut UtilsAdapter,
    map_lib_adapter: &'a mut MapLibAdapter,
    err_msg: String,
    err: &'a mut ErrorGen,
}
impl<'a> EmitCtx<'a> {
    pub fn new(
        table: &'a mut SymbolTable,
        mem_allocator: &'a MemoryAllocator,
        locals_tracker: &'a mut LocalsTracker,
        utils_adapter: &'a mut UtilsAdapter,
        map_lib_adapter: &'a mut MapLibAdapter,
        err_msg: &str,
        err: &'a mut ErrorGen,
    ) -> Self {
        Self {
            table,
            mem_allocator,
            locals_tracker,
            in_map_op: false,
            utils_adapter,
            map_lib_adapter,
            err_msg: err_msg.to_string(),
            err,
        }
    }
}

pub fn emit_probes<'h, T: Opcode<'h> + MacroOpcode<'h> + AddLocal>(
    probes: &mut [Probe],
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) {
    for probe in probes.iter_mut() {
        if let Some(body) = &mut probe.body {
            emit_body(body, strategy, injector, ctx);
        }
    }
}

pub fn emit_body<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    body: &Block,
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    let mut is_success = true;
    for stmt in body.stmts.iter() {
        is_success &= emit_stmt(stmt, strategy, injector, ctx);
    }
    is_success
}

/// A `Statement::Expr` whose expression is a call to a CompilerStatic
/// global function. Those get inlined via `emit_intrinsic` rather
/// than emitted as a normal `call` instruction. The follow-up emission
/// (drop the synthesized return value, etc.) varies by caller.
pub(crate) struct CompilerStaticStmtCall<'a> {
    pub fn_name: String,
    pub args: &'a [Expr],
    pub ret_ty: DataType,
}

/// Match a stand-alone statement against the CompilerStatic-call pattern.
/// Returns `None` for any other shape — in particular Lib/TypeUtil calls
/// don't take this path even when written as their own statement.
pub(crate) fn as_compiler_static_stmt_call<'a>(
    stmt: &'a Statement,
    table: &SymbolTable,
) -> Option<CompilerStaticStmtCall<'a>> {
    let Statement::Expr {
        expr:
            Expr::Call {
                fn_target,
                args,
                kind,
                ..
            },
        ..
    } = stmt
    else {
        return None;
    };
    let fn_name = match &**fn_target {
        Expr::VarId { name, .. } => name.clone(),
        _ => return None,
    };
    let ret_ty = match kind {
        CallKind::Intrinsic { name } => {
            let intr = intrinsics::lookup_global(name)?;
            if !matches!(intr.definition(), Definition::CompilerStatic) {
                return None;
            }
            intr.signature().ret.resolve()
        }
        CallKind::Global { rec_id, .. } => {
            let Record::Fn { def, ret_ty, .. } = table.get_record(*rec_id)? else {
                unreachable!("CallKind::Global resolved to non-Fn record");
            };
            if !matches!(def, Definition::CompilerStatic) {
                return None;
            }
            ret_ty.clone()
        }
        _ => return None,
    };
    Some(CompilerStaticStmtCall {
        fn_name,
        args,
        ret_ty,
    })
}

pub fn emit_stmt<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    stmt: &Statement,
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    // Probe bodies are pre-folded by FoldPass (dead-branch elimination).
    if let Some(call) = as_compiler_static_stmt_call(stmt, ctx.table) {
        let res = emit_intrinsic(call.fn_name, call.args, strategy, injector, ctx);
        drop_results(&call.ret_ty, injector);
        return res;
    }
    emit_stmt_inner(stmt, strategy, injector, ctx)
}

pub(crate) fn drop_results<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    ret_ty: &DataType,
    injector: &mut T,
) {
    let results = ret_ty.to_wasm_type();
    for _ in 0..results.len() {
        injector.drop();
    }
}

fn emit_intrinsic<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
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

fn emit_stmt_inner<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    stmt: &Statement,
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    match stmt {
        Statement::LibImport { .. } => true, // already handled!
        Statement::VarDecl { modifiers, .. } if !modifiers.is_unshared => {
            emit_decl_stmt(stmt, injector, ctx)
        }
        Statement::VarDecl { .. } => emit_unshared_decl_stmt(stmt, ctx),
        Statement::Assign { .. } => emit_assign_stmt(stmt, strategy, injector, ctx),
        Statement::Expr { expr, .. } => {
            let ret_tys = get_ret_tys_for(expr, ctx);
            let res = emit_expr(expr, None, strategy, injector, ctx);
            ret_tys
                .iter()
                .for_each(|ret_ty| drop_results(ret_ty, injector));

            res
        }
        Statement::Return { expr, .. } => emit_expr(expr, None, strategy, injector, ctx),
        Statement::If {
            cond, conseq, alt, ..
        } => {
            if alt.stmts.is_empty() {
                emit_if(cond, conseq, strategy, injector, ctx)
            } else {
                emit_if_else(cond, conseq, alt, strategy, injector, ctx)
            }
        }
        Statement::SetMap { .. } => {
            ctx.in_map_op = true;
            let res = emit_set_map_stmt(stmt, strategy, injector, ctx);
            ctx.in_map_op = false;
            res
        }
        Statement::Scope {
            block, scope_id, ..
        } => {
            ctx.table.enter_scope_by_id(*scope_id);
            let mut res = true;
            for s in block.stmts.iter() {
                res &= emit_stmt_inner(s, strategy, injector, ctx);
            }
            ctx.table.pop_scope();
            res
        }
    }
}

fn get_ret_tys_for(expr: &Expr, ctx: &mut EmitCtx) -> Vec<DataType> {
    let Expr::Call {
        kind, fn_target, ..
    } = expr
    else {
        return vec![DataType::empty_tuple()];
    };
    let fn_name = match fn_target.as_ref() {
        Expr::VarId { name, .. } => name.as_str(),
        _ => "",
    };
    match kind {
        CallKind::Lib { rec_id, .. } => {
            let Some(Record::LibFn { results, .. }) = ctx.table.get_record(*rec_id) else {
                unreachable!("CallKind::Lib resolved to non-LibFn record");
            };
            results.clone()
        }
        CallKind::TypeUtil { receiver_ty, .. } => {
            match intrinsics::lookup_method(receiver_ty, fn_name) {
                Some(i) => vec![i.signature().ret.resolve()],
                None => unreachable!("CallKind::TypeUtil resolved to unknown method `{fn_name}`"),
            }
        }
        CallKind::Intrinsic { name } => match intrinsics::lookup_global(name) {
            Some(i) => vec![i.signature().ret.resolve()],
            None => unreachable!("CallKind::Intrinsic resolved to unknown builtin `{name}`"),
        },
        CallKind::Global { rec_id, .. } => {
            let Some(Record::Fn { ret_ty, .. }) = ctx.table.get_record(*rec_id) else {
                unreachable!("CallKind::Global resolved to non-Fn record");
            };
            vec![ret_ty.clone()]
        }
        CallKind::Pending { .. } => unreachable!("unresolved call reached emission"),
    }
}

fn emit_decl_stmt<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    stmt: &Statement,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    match stmt {
        Statement::VarDecl {
            ty,
            name,
            definition,
            modifiers,
            ..
        } => {
            if modifiers.is_frame {
                // don't allocate frame vars at decl, lazily allocate on first read/write
                return true;
            }
            // look up in symbol table
            let var_rec_id = match ctx.table.lookup(name) {
                Some(rec_id) => rec_id,
                None => {
                    // add variables from body into symbol table (at this point, the verifier should
                    // have run to catch variable initialization without declaration)
                    ctx.table.put(
                        name.clone(),
                        Record::Var {
                            ty: ty.clone(),
                            value: None,
                            def: *definition,
                            addr: None,
                            fold_class: FoldClass::default(),
                            liveness: ValueLiveness::ProbeLocal,
                            requires: Vec::new(),
                            loc: None,
                        },
                    )
                }
            };
            let mut addr = match ctx.table.get_record_mut(var_rec_id) {
                Some(Record::Var { addr, .. }) => addr,
                Some(ty) => {
                    unreachable!(
                        "{} Incorrect variable record, expected Record::Var, found: {:?}",
                        ctx.err_msg, ty
                    );
                }
                None => {
                    unreachable!("{} Variable symbol does not exist!", ctx.err_msg);
                }
            };

            if let DataType::Map { .. } = ty {
                ctx.in_map_op = true;
                // TODO -- this behavior doesn't seem right for wei
                //    The map_id would need to be dynamic...not statically known!
                let map_id = ctx
                    .map_lib_adapter
                    .map_create(ty.clone(), injector, ctx.err);
                *addr = Some(vec![VarAddr::MapId { addr: map_id }]);
                ctx.in_map_op = false;

                return true;
            }

            let needs_reset = !modifiers.can_skip_reset;
            match &mut addr {
                Some(addrs) => {
                    let Some(first_addr) = addrs.first() else {
                        ctx.err.add_internal_error(
                            "empty-tuple-typed variable reached emit with no address",
                            stmt.loc(),
                        );
                        return false;
                    };
                    match first_addr {
                        VarAddr::Global { addr: _addr } | VarAddr::MapId { addr: _addr } => {
                            //ignore, initial setup is done in init_gen
                            true
                        }
                        VarAddr::MemLoc { .. } => {
                            //ignore, initial setup is done in $alloc
                            true
                        }
                        VarAddr::Local { .. } => {
                            handle_decl(addr, ty, needs_reset, ctx.locals_tracker, injector)
                        }
                    }
                }
                None => handle_decl(addr, ty, needs_reset, ctx.locals_tracker, injector),
            }
        }
        _ => {
            unreachable!("{} Wrong statement type, should be `assign`", ctx.err_msg);
        }
    }
}
fn handle_decl<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    addr: &mut Option<Vec<VarAddr>>,
    ty: &DataType,
    needs_reset: bool,
    locals_tracker: &mut LocalsTracker,
    injector: &mut T,
) -> bool {
    // If the local already exists, it would be because the probe has been
    // emitted at another opcode location. Simply overwrite the previously saved
    // address.
    let wasm_ty = ty.to_wasm_type();
    let mut addrs = Vec::with_capacity(wasm_ty.len());
    for wty in wasm_ty.iter() {
        let id = locals_tracker.use_local(*wty, injector);
        // skip reset if a variable is written to before use
        if needs_reset {
            zero_local(*wty, LocalID(id), injector);
        }
        addrs.push(VarAddr::Local { addr: id });
    }
    *addr = Some(addrs);
    true
}

fn zero_local<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    ty: WirmType,
    local: LocalID,
    injector: &mut T,
) {
    match ty {
        WirmType::I32 => injector.i32_const(0),
        WirmType::I64 => injector.i64_const(0),
        WirmType::F32 => injector.f32_const(0f32),
        WirmType::F64 => injector.f64_const(0f64),
        WirmType::FuncRef | WirmType::FuncRefNull => injector.ref_null(HeapType::Abstract {
            shared: false,
            ty: AbstractHeapType::Func,
        }),
        other => {
            unimplemented!("cannot zero-initialize a probe-local wasm local of type {other:?}")
        }
    };
    injector.local_set(local);
}

/// Ensure a `frame` variable's backing local exists
fn ensure_frame_local<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    name: &str,
    injector: &mut T,
    ctx: &mut EmitCtx,
) {
    let Some(rec_id) = ctx.table.lookup(name) else {
        return;
    };
    let wasm_tys = match ctx.table.get_record(rec_id) {
        Some(Record::Var {
            liveness: ValueLiveness::Frame,
            ty,
            ..
        }) => ty.to_wasm_type(),
        _ => return,
    };
    let ids = ctx
        .locals_tracker
        .use_frame_local(rec_id, &wasm_tys, injector);
    if let Some(Record::Var { addr, .. }) = ctx.table.get_record_mut(rec_id) {
        *addr = Some(
            ids.into_iter()
                .map(|addr| VarAddr::Local { addr })
                .collect(),
        );
    }
}

fn emit_unshared_decl_stmt(stmt: &Statement, ctx: &mut EmitCtx) -> bool {
    if let Statement::VarDecl { modifiers, .. } = stmt {
        if modifiers.is_unshared {
            // ignore, this statement has already been processed!
            return true;
        }
    }
    unreachable!(
        "{} Wrong statement type, should be `unshared` decl, got: {:?}",
        ctx.err_msg, stmt
    );
}

fn emit_assign_stmt<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    stmt: &Statement,
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    match stmt {
        Statement::Assign { var_id, expr, .. } => {
            // Save off primitives to symbol table
            let part_tys = match &var_id {
                Expr::VarId { name, .. } => {
                    let rec = ctx.table.lookup_var_mut(name, true).unwrap();
                    let Record::Var { ty, .. } = rec else {
                        unreachable!("unexpected type");
                    };
                    ty.to_wasm_type()
                }
                Expr::TupleGet { .. } => {
                    // Assign to a specific element: part_tys is that element's wasm types
                    let elem_ty = get_tuple_element_type(var_id, ctx);
                    elem_ty.to_wasm_type()
                }
                _ => {
                    unreachable!("{} Expected VarId or TupleGet, got {var_id:?}", ctx.err_msg);
                }
            };

            let mut is_success = true;
            if !emit_expr(expr, None, strategy, injector, ctx) {
                return false;
            }
            // now the full expression is on the stack
            // save the parts to local values so we can store 1-by-1.
            // The stack is LIFO, so the LAST wasm type pushed is at the top.
            // Iterate part_tys in reverse so each local_set pops the matching type.
            let mut part_locals = vec![];
            for ty in part_tys.iter().rev() {
                let local = LocalID(ctx.locals_tracker.use_local(*ty, injector));
                part_locals.push(local);

                injector.local_set(local);
            }

            // part_locals is now [last_ty_local, ..., first_ty_local].
            // Reversing it gives forward order with idx matching emit_set's idx parameter.
            for (idx, local) in part_locals.iter().rev().enumerate() {
                // memory offset goes BEFORE the value to store
                possibly_emit_memaddr_calc_offset(var_id, injector, ctx);

                // the VALUE goes next
                injector.local_get(*local);

                // Emit the instruction that sets the variable's value to the emitted expression
                is_success &= emit_set(var_id, Some(idx), injector, ctx);
            }
            is_success
        }
        _ => {
            unreachable!(
                "{} \
                    Wrong statement type, should be `assign`",
                ctx.err_msg
            );
        }
    }
}

fn emit_set_map_stmt<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    stmt: &Statement,
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    ctx.in_map_op = true;
    if let Statement::SetMap { map, key, val, .. } = stmt {
        let Some((map_addr, key_ty, val_ty)) = get_map_info(map, ctx) else {
            return false;
        };

        match map_addr {
            VarAddr::MapId { addr } => {
                injector.u32_const(addr);
            }
            VarAddr::Local { addr } => {
                injector.local_get(LocalID(addr));
            }
            VarAddr::MemLoc {
                mem_id,
                ty,
                var_offset,
            } => {
                assert!(matches!(ty, DataType::Map { .. }));
                // Get the map_id from memory!
                ctx.mem_allocator.get_from_mem(
                    mem_id,
                    &DataType::I32,
                    var_offset,
                    ctx.table,
                    injector,
                );
            }
            other => unreachable!("Did not expect this address type: {:?}", other),
        };
        emit_expr(key, None, strategy, injector, ctx);
        emit_expr(val, None, strategy, injector, ctx);
        ctx.map_lib_adapter.map_insert(
            key_ty,
            val_ty,
            injector,
            ctx.utils_adapter,
            ctx.mem_allocator,
            ctx.err,
        );
    } else {
        unreachable!(
            "{} \
            Wrong statement type, should be `set_map`",
            ctx.err_msg
        );
    }
    ctx.in_map_op = false;
    true
}

// transform a whamm type to default wasm type, used for creating new global
// TODO: Might be more generic to also include Local
pub fn whamm_type_to_wasm_global(
    app_wasm: &mut Module,
    ty: &DataType,
    loc: &Option<Location>,
    init_expr: Option<InitExpr>,
) -> Vec<(GlobalID, WirmType)> {
    let wirm_ty = ty.to_wasm_type();

    let mut globals = vec![];
    for ty in wirm_ty.iter() {
        match ty {
            WirmType::I32 => {
                let global_id = app_wasm.add_global_with_tag(
                    init_expr
                        .clone()
                        .unwrap_or(InitExpr::new(vec![InitInstr::Value(WirmValue::I32(0))])),
                    WirmType::I32,
                    true,
                    false,
                    get_tag_for(loc),
                );
                globals.push((global_id, WirmType::I32));
            }
            WirmType::I64 => {
                let global_id = app_wasm.add_global_with_tag(
                    init_expr
                        .clone()
                        .unwrap_or(InitExpr::new(vec![InitInstr::Value(WirmValue::I64(0))])),
                    WirmType::I64,
                    true,
                    false,
                    get_tag_for(loc),
                );
                globals.push((global_id, WirmType::I64));
            }
            WirmType::F32 => {
                let global_id = app_wasm.add_global_with_tag(
                    init_expr
                        .clone()
                        .unwrap_or(InitExpr::new(vec![InitInstr::Value(WirmValue::F32(0f32))])),
                    WirmType::F32,
                    true,
                    false,
                    get_tag_for(loc),
                );
                globals.push((global_id, WirmType::F32));
            }
            WirmType::F64 => {
                let global_id = app_wasm.add_global_with_tag(
                    init_expr
                        .clone()
                        .unwrap_or(InitExpr::new(vec![InitInstr::Value(WirmValue::F64(0f64))])),
                    WirmType::F64,
                    true,
                    false,
                    get_tag_for(loc),
                );
                globals.push((global_id, WirmType::F64));
            }
            _ => unimplemented!(),
        }
    }

    globals
}

pub fn emit_global_getter(
    app_wasm: &mut Module,
    global_id: &u32,
    name: String,
    ty: WirmType,
    loc: &Option<Location>,
) -> FunctionID {
    let getter_params = vec![];
    let getter_res = vec![ty];

    let mut getter = FunctionBuilder::new(&getter_params, &getter_res);
    getter.global_get(GlobalID(*global_id));

    let getter_id = getter.finish_module_with_tag(app_wasm, get_tag_for(loc));
    let fn_name = whamm_inserted_name(&format!("get_{name}"));
    app_wasm.set_fn_name(getter_id, fn_name.clone());
    app_wasm
        .exports
        .add_export_func_with_tag(fn_name, *getter_id, get_tag_for(&None));

    getter_id
}

pub fn block_type_to_wasm(block: &Block) -> BlockType {
    match &block.results {
        None => BlockType::Empty,
        Some(return_ty) => {
            let wasm_ty = return_ty.to_wasm_type();
            if wasm_ty.len() == 1 {
                BlockType::Type(*wasm_ty.first().unwrap())
            } else {
                todo!()
            }
        }
    }
}

fn possibly_emit_memaddr_calc_offset<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    var_id: &Expr,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    // Resolve to the root variable name (handles both VarId and TupleGet)
    let root_name = match var_id {
        Expr::VarId { name, .. } => name.clone(),
        Expr::TupleGet { .. } => collect_tuple_get_chain(var_id).0,
        _ => unreachable!(
            "{} Expected VarId or TupleGet, got: {var_id:?}",
            ctx.err_msg
        ),
    };
    let Some(Record::Var { addr, .. }) = ctx.table.lookup_var_mut(&root_name, true) else {
        unreachable!("unexpected type");
    };

    let mut is_mem_loc = false;
    if let Some(addrs) = addr {
        for addr in addrs.iter() {
            if let VarAddr::MemLoc { .. } = addr {
                is_mem_loc = true;
            };
        }
    }
    if is_mem_loc {
        ctx.mem_allocator.emit_addr(ctx.table, injector);
    }
    true
}

fn emit_set<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    var_id: &Expr,
    idx: Option<usize>, // optionally specify a specific part of the expression to set
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    // If writing a frame var, make sure this function's dedicated local exists first.
    match var_id {
        Expr::VarId { name, .. } => ensure_frame_local(name, injector, ctx),
        Expr::TupleGet { .. } => {
            ensure_frame_local(&collect_tuple_get_chain(var_id).0, injector, ctx)
        }
        _ => {}
    }

    if let Expr::TupleGet { .. } = var_id {
        // Setting a specific tuple element: compute the wasm address range and set
        let (root_name, indices) = collect_tuple_get_chain(var_id);
        let root_ty = {
            let Some(Record::Var { ty, .. }) = ctx.table.lookup_var(&root_name, true) else {
                unreachable!("unexpected type for tuple set");
            };
            ty.clone()
        };
        let (wasm_start, _wasm_count) = resolve_tuple_access_range(&root_ty, &indices);
        let addrs = {
            let Some(Record::Var { addr, loc, .. }) = ctx.table.lookup_var(&root_name, true) else {
                unreachable!("unexpected type");
            };
            let Some(addrs) = addr else {
                ctx.err.type_check_error(
                    format!("Variable assigned before declared: {}", root_name),
                    &line_col_from_loc(loc),
                );
                return false;
            };
            addrs.clone()
        };
        // idx here is the index within the element's wasm types (e.g. 0=ptr, 1=len for str)
        let effective_idx = wasm_start + idx.unwrap_or(0);
        if !addrs.is_empty() {
            match &addrs[0] {
                VarAddr::MemLoc { .. } => {
                    // Single MemLoc for the whole tuple; pass effective_idx so set_in_mem
                    // can walk the tuple to find the right element and byte offset.
                    addr_set(
                        &addrs[0].clone(),
                        Some(effective_idx),
                        &root_name,
                        injector,
                        ctx,
                    );
                }
                VarAddr::Local { .. } | VarAddr::Global { .. } => {
                    // One addr per WASM element.
                    if let Some(addr) = addrs.get(effective_idx) {
                        addr_set(addr, None, &root_name, injector, ctx);
                    }
                }
                _ => {}
            }
        }
        return true;
    }

    if let Expr::VarId { name, .. } = var_id {
        let Some(Record::Var { addr, loc, .. }) = ctx.table.lookup_var(name, true) else {
            unreachable!("unexpected type");
        };

        // this will be different based on if this is a global or local var
        if let Some(addrs) = addr {
            if let Some(idx) = idx {
                if let Some(addr) = addrs.get(idx) {
                    addr_set(addr, None, name, injector, ctx);
                    return true;
                }
            }

            for addr in addrs.iter().rev() {
                addr_set(addr, idx, name, injector, ctx);
            }

            true
        } else {
            ctx.err.type_check_error(
                format!("Variable assigned before declared: {}", name),
                &line_col_from_loc(loc),
            );
            false
        }
    } else {
        unreachable!("{} Expected VarId or TupleGet.", ctx.err_msg);
    }
}

fn addr_set<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    addr: &VarAddr,
    idx: Option<usize>, // optionally specify a specific part of the expression to set
    name: &str,
    injector: &mut T,
    ctx: &EmitCtx,
) {
    match addr {
        VarAddr::Global { addr } => {
            injector.global_set(GlobalID(*addr));
        }
        VarAddr::MemLoc {
            mem_id,
            ty,
            var_offset,
            ..
        } => {
            ctx.mem_allocator
                .set_in_mem(*var_offset, *mem_id, &ty.clone(), idx, injector);
        }
        VarAddr::Local { addr } => {
            injector.local_set(LocalID(*addr));
        }
        VarAddr::MapId { .. } => {
            unreachable!("This should have been caught during type checking. Attempted to assign a var to Map: {}", name)
        }
    }
}

fn emit_if_preamble<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    condition: &Expr,
    conseq: &Block,
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    let mut is_success = true;

    // emit the condition of the `if` expression
    is_success &= emit_expr(condition, None, strategy, injector, ctx);
    // emit the beginning of the if block
    injector.if_stmt(block_type_to_wasm(conseq));
    // emit the consequent body
    is_success &= emit_body(conseq, strategy, injector, ctx);

    // INTENTIONALLY DON'T END IF BLOCK
    is_success
}

fn emit_if_else_preamble<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    condition: &Expr,
    conseq: &Block,
    alternate: &Block,
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    let mut is_success = true;

    is_success &= emit_if_preamble(condition, conseq, strategy, injector, ctx);

    // emit the beginning of the else
    injector.else_stmt();

    // emit the alternate body
    is_success &= emit_body(alternate, strategy, injector, ctx);

    // INTENTIONALLY DON'T END IF/ELSE BLOCK

    is_success
}

fn emit_if<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    condition: &Expr,
    conseq: &Block,
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    let mut is_success = true;

    is_success &= emit_if_preamble(condition, conseq, strategy, injector, ctx);

    // emit the end of the if block
    injector.end();
    is_success
}

fn emit_if_else<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    condition: &Expr,
    conseq: &Block,
    alternate: &Block,
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    let mut is_success = true;

    is_success &= emit_if_else_preamble(condition, conseq, alternate, strategy, injector, ctx);

    // emit the end of the if block
    injector.end();
    is_success
}

pub(crate) fn emit_expr<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    expr: &Expr,
    idx: Option<usize>, // optionally specify a specific part of the expression to emit
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    // Expressions are pre-folded by the pre-emit fold pass (InstrGenerator::emit_probe /
    // FoldPass) before reaching here; no inline folding is needed.
    match expr {
        Expr::UnOp {
            op,
            expr,
            done_on,
            loc,
        } => {
            let Some(done_on) = done_on else {
                ctx.err.add_internal_error(
                    &format!(
                        "{}\n\tUnOp `done_on` should have been set by the type checker",
                        ctx.err_msg
                    ),
                    loc,
                );
                return false;
            };
            let mut is_success = emit_expr(expr, None, strategy, injector, ctx);
            is_success &= emit_unop(op, done_on, loc, injector, ctx);
            is_success
        }
        Expr::BinOp {
            lhs,
            op,
            rhs,
            done_on,
            loc,
        } => {
            let Some(done_on) = done_on else {
                ctx.err.add_internal_error(
                    &format!(
                        "{}\n\tBinOp `done_on` should have been set by the type checker",
                        ctx.err_msg
                    ),
                    loc,
                );
                return false;
            };
            let mut is_success = emit_expr(lhs, None, strategy, injector, ctx);
            is_success &= emit_expr(rhs, None, strategy, injector, ctx);
            is_success &= emit_binop(op, done_on, injector, ctx);
            is_success
        }
        Expr::Ternary {
            cond,
            conseq,
            alt,
            ty,
            loc,
        } => {
            let Some(ty) = ty else {
                ctx.err.add_internal_error(
                    &format!(
                        "{}\n\tthe result type of the ternary should have been set in the type checker",
                        ctx.err_msg
                    ),
                    loc,
                );
                return false;
            };

            let conseq_block = Block {
                stmts: vec![Statement::Expr {
                    expr: *(*conseq).clone(),
                    loc: None,
                }],
                results: Some(ty.clone()),
                loc: None,
            };
            let alt_block = Block {
                stmts: vec![Statement::Expr {
                    expr: *(*alt).clone(),
                    loc: None,
                }],
                results: Some(ty.clone()),
                loc: None,
            };
            emit_if_else(cond, &conseq_block, &alt_block, strategy, injector, ctx)
        }
        Expr::Call {
            fn_target,
            args,
            kind,
            ..
        } => {
            let fn_name = match fn_target.as_ref() {
                Expr::VarId { name, .. } => name.clone(),
                _ => unreachable!("unexpected type: {fn_target:?}"),
            };

            // Type-utility calls (e.g. `var_str.contains(needle)`) get
            // dispatched to specialized inlining helpers; they never become
            // a plain `call` instruction.
            if let CallKind::TypeUtil {
                receiver_var,
                receiver_ty,
                receiver_def,
                ..
            } = kind
            {
                return handle_type_utils_call(
                    receiver_var,
                    receiver_ty,
                    *receiver_def,
                    fn_name,
                    args,
                    strategy,
                    injector,
                    ctx,
                );
            }

            if let CallKind::Intrinsic { name } = kind {
                let def = intrinsics::lookup_global(name)
                    .map(|i| i.definition())
                    .unwrap_or(Definition::CompilerStatic);
                if matches!(def, Definition::CompilerDynamic) {
                    // push args then call the registered FID for this intrinsic
                    let mut is_success = true;
                    for arg in args.iter() {
                        is_success &= emit_expr(arg, None, strategy, injector, ctx);
                    }
                    ctx.utils_adapter.call(name, injector, ctx.err);
                    return is_success;
                }
                return emit_intrinsic(name.clone(), args, strategy, injector, ctx);
            }

            // For everything else, look up the addr from the resolved record.
            // CompilerStatic global calls have their own special-emission path.
            let addr = match kind {
                CallKind::Lib { rec_id, .. } => {
                    let Some(Record::LibFn { addr, .. }) = ctx.table.get_record(*rec_id) else {
                        unreachable!("CallKind::Lib resolved to non-LibFn record");
                    };
                    *addr
                }
                CallKind::Global { rec_id, .. } => {
                    let Some(Record::Fn { def, addr, .. }) = ctx.table.get_record(*rec_id) else {
                        unreachable!("CallKind::Global resolved to non-Fn record");
                    };
                    if matches!(def, Definition::CompilerStatic) {
                        return emit_intrinsic(fn_name, args, strategy, injector, ctx);
                    }
                    *addr
                }
                CallKind::Pending { .. } => {
                    // Should not happen — both the verifier and post-typecheck
                    // synthesizers (folder, string-utils) populate this.
                    ctx.err.add_internal_error(
                        &format!(
                            "{}\n\tunresolved call reached emission: {fn_name}",
                            ctx.err_msg
                        ),
                        expr.loc(),
                    );
                    return false;
                }
                CallKind::TypeUtil { .. } | CallKind::Intrinsic { .. } => {
                    unreachable!("handled above")
                }
            };

            // Emit args. Args carry their own CallKind, so there's no ambient
            // context to clear — issue #305 is structurally impossible here.
            let mut is_success = true;
            for arg in args.iter() {
                is_success = emit_expr(arg, None, strategy, injector, ctx);
            }

            if let Some(f_id) = addr {
                injector.call(FunctionID(f_id));
            } else {
                ctx.err.add_internal_error(
                    &format!(
                        "{}\n\tfn_target address not in symbol table for '{fn_name}', not emitted yet...",
                        ctx.err_msg
                    ),
                    expr.loc(),
                );
            }
            is_success
        }
        Expr::VarId { name, .. } => {
            // If reading a frame var, make sure this function's dedicated local exists first.
            ensure_frame_local(name, injector, ctx);
            let addr = match ctx.table.lookup_var_mut(name, true) {
                Some(Record::Var { addr, def, .. }) => {
                    if matches!(def, Definition::CompilerStatic) && addr.is_none() {
                        ctx.err.add_internal_error(
                            &format!(
                                "compiler-static variable `{name}` was not folded before emission"
                            ),
                            expr.loc(),
                        );
                        return false;
                    } else {
                        // clone to avoid two mutable borrows of `ctx.table`
                        addr.clone()
                    }
                }
                _ => {
                    ctx.err.add_internal_error(
                        &format!("variable `{name}` not in scope, but reached emit"),
                        expr.loc(),
                    );
                    return false;
                }
            };
            // this will be different based on if this is a global or local var
            if let Some(addrs) = addr {
                let is_success = true;
                for addr in addrs.clone().iter() {
                    match addr {
                        VarAddr::Global { addr } => {
                            injector.global_get(GlobalID(*addr));
                        }
                        VarAddr::Local { addr } => {
                            injector.local_get(LocalID(*addr));
                        }
                        VarAddr::MemLoc {
                            mem_id,
                            ty,
                            var_offset,
                        } => {
                            ctx.mem_allocator.get_from_mem(
                                *mem_id,
                                &ty.clone(),
                                *var_offset,
                                ctx.table,
                                injector,
                            );
                        }
                        VarAddr::MapId { .. } => {
                            ctx.err.add_internal_error(
                                &format!("map variable `{name}` reached emit as a value"),
                                expr.loc(),
                            );
                            return false;
                        }
                    }
                }
                is_success
            } else {
                ctx.err.add_internal_error(
                    &format!("variable `{name}` not in scope, but reached emit"),
                    expr.loc(),
                );
                false
            }
        }
        Expr::Primitive { val, .. } => emit_value(val, idx, strategy, injector, ctx),
        Expr::MapGet { .. } => emit_map_get(expr, strategy, injector, ctx),
        Expr::TupleGet { .. } => emit_tuple_get(expr, injector, ctx),
    }
}

fn handle_type_utils_call<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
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
        "addr" => StringUtils::addr_of(&target, strategy, injector, ctx),
        "len" => StringUtils::len_dynamic(&target, strategy, injector, ctx),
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
        "addr" => StringUtils::addr_of(&target, strategy, injector, ctx),
        "len" => StringUtils::len_dynamic(&target, strategy, injector, ctx),
        "starts_with" => StringUtils::starts_with_dynamic(&target, args, strategy, injector, ctx),
        "ends_with" => StringUtils::ends_with_dynamic(&target, args, strategy, injector, ctx),
        "contains" => StringUtils::contains_dynamic(&target, args, strategy, injector, ctx),
        _ => {
            unreachable!(
                "{} Could not find handler for static function with name: {}",
                ctx.err_msg, target_fn_name
            );
        }
    }
}

fn emit_binop<'a, T: Opcode<'a> + AddLocal>(
    op: &BinOp,
    done_on: &DataType,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    assert!(
        !matches!(done_on, DataType::TypeParam(_)),
        "binary op reached codegen with an unresolved type parameter `{done_on}`; generic probes must be monomorphized before emit"
    );
    match op {
        BinOp::And => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::U32
                | DataType::I32
                | DataType::Boolean => injector.i32_and(),
                DataType::U64 | DataType::I64 => injector.i64_and(),
                DataType::F32 => {
                    injector.i32_reinterpret_f32();
                    injector.i32_and();
                    injector.f32_reinterpret_i32()
                }
                DataType::F64 => {
                    injector.i64_reinterpret_f64();
                    injector.i64_and();
                    injector.f64_reinterpret_i64()
                }
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support logical AND for {done_on}")
                }
                _ => {
                    unreachable!("Attempted logical AND for {done_on}")
                }
            };
        }
        BinOp::Or => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::U32
                | DataType::I32
                | DataType::Boolean => injector.i32_or(),
                DataType::U64 | DataType::I64 => injector.i64_or(),
                DataType::F32 => {
                    injector.i32_reinterpret_f32();
                    injector.i32_or();
                    injector.f32_reinterpret_i32()
                }
                DataType::F64 => {
                    injector.i64_reinterpret_f64();
                    injector.i64_or();
                    injector.f64_reinterpret_i64()
                }
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support logical OR for {done_on}")
                }
                _ => {
                    unreachable!("Attempted logical OR for {done_on}")
                }
            };
        }
        BinOp::EQ => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::U32
                | DataType::I32
                | DataType::Boolean => injector.i32_eq(),
                DataType::U64 | DataType::I64 => injector.i64_eq(),
                DataType::F32 => injector.f32_eq(),
                DataType::F64 => injector.f64_eq(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    // todo: str
                    unimplemented!("We do not support equal for {done_on}")
                }
                _ => {
                    unreachable!("Attempted equal for {done_on}")
                }
            };
        }
        BinOp::NE => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::U32
                | DataType::I32
                | DataType::Boolean => injector.i32_ne(),
                DataType::U64 | DataType::I64 => injector.i64_ne(),
                DataType::F32 => injector.f32_ne(),
                DataType::F64 => injector.f64_ne(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    // todo: str
                    unimplemented!("We do not support not equal for {done_on}")
                }
                _ => {
                    unreachable!("Attempted not equal for {done_on}")
                }
            };
        }
        BinOp::GE => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::I32
                | DataType::Boolean => injector.i32_ge_s(),
                DataType::U32 => injector.i32_ge_u(),
                DataType::U64 => injector.i64_ge_u(),
                DataType::I64 => injector.i64_ge_s(),
                DataType::F32 => injector.f32_ge(),
                DataType::F64 => injector.f64_ge(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support greater than or equal to for {done_on}")
                }
                _ => {
                    unreachable!("Attempted greater than or equal to for {done_on}")
                }
            };
        }
        BinOp::GT => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::I32
                | DataType::Boolean => injector.i32_gt_s(),
                DataType::U32 => injector.i32_gt_u(),
                DataType::U64 => injector.i64_gt_u(),
                DataType::I64 => injector.i64_gt_s(),
                DataType::F32 => injector.f32_gt(),
                DataType::F64 => injector.f64_gt(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support greater than for {done_on}")
                }
                _ => {
                    unreachable!("Attempted greater than for {done_on}")
                }
            };
        }
        BinOp::LE => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::I32
                | DataType::Boolean => injector.i32_le_s(),
                DataType::U32 => injector.i32_le_u(),
                DataType::U64 => injector.i64_le_u(),
                DataType::I64 => injector.i64_le_s(),
                DataType::F32 => injector.f32_le(),
                DataType::F64 => injector.f64_le(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support less than or equal to for {done_on}")
                }
                _ => {
                    unreachable!("Attempted less then or equal to for {done_on}")
                }
            };
        }
        BinOp::LT => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::I32
                | DataType::Boolean => injector.i32_lt_s(),
                DataType::U32 => injector.i32_lt_u(),
                DataType::U64 => injector.i64_lt_u(),
                DataType::I64 => injector.i64_lt_s(),
                DataType::F32 => injector.f32_lt(),
                DataType::F64 => injector.f64_lt(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support less than for {done_on}")
                }
                _ => {
                    unreachable!("Attempted less than for {done_on}")
                }
            };
        }
        BinOp::Add => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::U32
                | DataType::I32
                | DataType::Boolean => {
                    injector.i32_add();
                    // convert back if smaller than i32 and signed
                    match done_on {
                        DataType::U8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and()
                        }
                        DataType::I8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and();
                            injector.i32_extend8_s()
                        }
                        DataType::U16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and()
                        }
                        DataType::I16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and();
                            injector.i32_extend16_s()
                        }
                        _ => injector,
                    }
                }
                DataType::U64 | DataType::I64 => injector.i64_add(),
                DataType::F32 => injector.f32_add(),
                DataType::F64 => injector.f64_add(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support addition for {done_on}")
                }
                _ => {
                    unreachable!("Attempted addition for {done_on}")
                }
            };
        }
        BinOp::Subtract => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::U32
                | DataType::I32
                | DataType::Boolean => {
                    injector.i32_sub();
                    // convert back if smaller than i32 and signed
                    match done_on {
                        DataType::U8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and()
                        }
                        DataType::I8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and();
                            injector.i32_extend8_s()
                        }
                        DataType::U16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and()
                        }
                        DataType::I16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and();
                            injector.i32_extend16_s()
                        }
                        _ => injector,
                    }
                }
                DataType::U64 | DataType::I64 => injector.i64_sub(),
                DataType::F32 => injector.f32_sub(),
                DataType::F64 => injector.f64_sub(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support subtract for {done_on}")
                }
                _ => {
                    unreachable!("Attempted subtract for {done_on}")
                }
            };
        }
        BinOp::Multiply => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::U32
                | DataType::I32
                | DataType::Boolean => {
                    injector.i32_mul();
                    // convert back if smaller than i32 and signed
                    match done_on {
                        DataType::U8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and()
                        }
                        DataType::I8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and();
                            injector.i32_extend8_s()
                        }
                        DataType::U16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and()
                        }
                        DataType::I16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and();
                            injector.i32_extend16_s()
                        }
                        _ => injector,
                    }
                }
                DataType::U64 | DataType::I64 => injector.i64_mul(),
                DataType::F32 => injector.f32_mul(),
                DataType::F64 => injector.f64_mul(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support multiply for {done_on}")
                }
                _ => {
                    unreachable!("Attempted multiply for {done_on}")
                }
            };
        }
        BinOp::Divide => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::I32
                | DataType::Boolean => {
                    injector.i32_div_s();
                    // convert back if smaller than i32 and signed
                    match done_on {
                        DataType::U8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and()
                        }
                        DataType::I8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and();
                            injector.i32_extend8_s()
                        }
                        DataType::U16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and()
                        }
                        DataType::I16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and();
                            injector.i32_extend16_s()
                        }
                        _ => injector,
                    }
                }
                DataType::U32 => injector.i32_div_u(),
                DataType::U64 => injector.i64_div_u(),
                DataType::I64 => injector.i64_div_s(),
                DataType::F32 => injector.f32_div(),
                DataType::F64 => injector.f64_div(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support divide for {done_on}")
                }
                _ => {
                    unreachable!("Attempted divide for {done_on}")
                }
            };
        }
        BinOp::Modulo => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::I32
                | DataType::Boolean => {
                    injector.i32_rem_s();
                    // convert back if smaller than i32 and signed
                    match done_on {
                        DataType::U8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and()
                        }
                        DataType::I8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and();
                            injector.i32_extend8_s()
                        }
                        DataType::U16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and()
                        }
                        DataType::I16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and();
                            injector.i32_extend16_s()
                        }
                        _ => injector,
                    }
                }
                DataType::U32 => injector.i32_rem_u(),
                DataType::U64 => injector.i64_rem_u(),
                DataType::I64 => injector.i64_rem_s(),
                #[rustfmt::skip]
                DataType::F32 => {
                    let a = LocalID(ctx.locals_tracker.use_local(WirmType::F32, injector));
                    let b = LocalID(ctx.locals_tracker.use_local(WirmType::F32, injector));

                    // Step 0: Do some stack juggling
                    injector.local_set(b)
                        .local_set(a)
                        .local_get(a)
                        .local_get(b)

                        // Step 1: Divide a by b
                        .f32_div()

                        // Step 2: Floor the result
                        .f32_floor()

                        // Step 3: Multiply the floor result by b
                        .local_get(b)
                        .f32_mul()
                        .local_set(b)

                        // Step 4: Subtract the result of the multiplication from a to get the remainder
                        .local_get(a)
                        .local_get(b)
                        .f32_sub()

                        // Step 5: Make sure the sign is the same as the first operand
                        .local_get(a)
                        .f32_copysign()
                }
                #[rustfmt::skip]
                DataType::F64 => {
                    let a = LocalID(ctx.locals_tracker.use_local(WirmType::F64, injector));
                    let b = LocalID(ctx.locals_tracker.use_local(WirmType::F64, injector));

                    // Step 0: Do some stack juggling
                    injector.local_set(b)
                        .local_set(a)
                        .local_get(a)
                        .local_get(b)

                        // Step 1: Divide a by b
                        .f64_div()

                        // Step 2: Floor the result
                        .f64_floor()

                        // Step 3: Multiply the floor result by b
                        .local_get(b)
                        .f64_mul()
                        .local_set(b)

                        // Step 4: Subtract the result of the multiplication from a to get the remainder
                        .local_get(a)
                        .local_get(b)
                        .f64_sub()

                        // Step 5: Make sure the sign is the same as the first operand
                        .local_get(a)
                        .f64_copysign()
                }
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support modulo for {done_on}")
                }
                _ => {
                    unreachable!("Attempted modulo for {done_on}")
                }
            };
        }
        BinOp::LShift => {
            match done_on {
                DataType::U8
                | DataType::I8
                | DataType::U16
                | DataType::I16
                | DataType::U32
                | DataType::I32
                | DataType::Boolean => {
                    injector.i32_shl();
                    // convert back if smaller than i32 and signed
                    match done_on {
                        DataType::U8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and()
                        }
                        DataType::I8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and();
                            injector.i32_extend8_s()
                        }
                        DataType::U16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and()
                        }
                        DataType::I16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and();
                            injector.i32_extend16_s()
                        }
                        _ => injector,
                    }
                }
                DataType::U64 | DataType::I64 => injector.i64_shl(),
                DataType::FuncRef
                | DataType::Str     // todo
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!()
                }
                _ => unreachable!(),
            };
        }
        BinOp::RShift => {
            match done_on {
                DataType::U8 | DataType::U16 | DataType::U32 | DataType::Boolean => {
                    injector.i32_shr_u()
                }
                DataType::I8 | DataType::I16 | DataType::I32 => injector.i32_shr_s(),
                DataType::U64 => injector.i64_shr_u(),
                DataType::I64 => injector.i64_shr_s(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support right shift for {done_on}")
                }
                _ => {
                    unreachable!("Attempted right shift for {done_on}")
                }
            };
        }
        BinOp::BitAnd => {
            match done_on {
                DataType::U8
                | DataType::U16
                | DataType::U32
                | DataType::I8
                | DataType::I16
                | DataType::I32
                | DataType::Boolean => injector.i32_and(),
                DataType::U64 | DataType::I64 => injector.i64_and(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support bitwise AND for {done_on}")
                }
                _ => {
                    unreachable!("Attempted bitwise AND for {done_on}")
                }
            };
        }
        BinOp::BitOr => {
            match done_on {
                DataType::U8
                | DataType::U16
                | DataType::U32
                | DataType::I8
                | DataType::I16
                | DataType::I32
                | DataType::Boolean => injector.i32_or(),
                DataType::U64 | DataType::I64 => injector.i64_or(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support bitwise OR for {done_on}")
                }
                _ => {
                    unreachable!("Attempted bitwise OR for {done_on}")
                }
            };
        }
        BinOp::BitXor => {
            match done_on {
                DataType::U8
                | DataType::U16
                | DataType::U32
                | DataType::I8
                | DataType::I16
                | DataType::I32
                | DataType::Boolean => injector.i32_xor(),
                DataType::U64 | DataType::I64 => injector.i64_xor(),
                DataType::F32 | DataType::F64 => unreachable!(),
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support bitwise XOR for {done_on}")
                }
                _ => {
                    unreachable!("Attempted bitwise XOR for {done_on}")
                }
            };
        }
    }
    true
}

fn emit_unop<'a, T: Opcode<'a>>(
    op: &UnOp,
    done_on: &DataType,
    loc: &Option<Location>,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    assert!(
        !matches!(done_on, DataType::TypeParam(_)),
        "unary op reached codegen with an unresolved type parameter `{done_on}`; generic probes must be monomorphized before emit"
    );
    match op {
        UnOp::Cast { target } => {
            match (done_on, target) {
                // From U8
                (
                    DataType::U8,
                    DataType::U8
                    | DataType::I8
                    | DataType::U16
                    | DataType::I16
                    | DataType::U32
                    | DataType::I32,
                ) => {} // nothing to do
                (DataType::U8, DataType::Boolean) => {
                    // "truthy" (if it DOES NOT equal 0)
                    injector.i32_eqz();
                    injector.i32_eqz();
                }
                (DataType::U8, DataType::U64 | DataType::I64) => {
                    injector.i64_extend_i32_u();
                }
                (DataType::U8, DataType::F32) => {
                    injector.f32_convert_i32_u();
                }
                (DataType::U8, DataType::F64) => {
                    injector.f64_convert_i32_u();
                }
                (DataType::U8, _) => {
                    ctx.err.add_internal_error(
                        &format!("unsupported cast from `{done_on}` to `{target}` reached emit"),
                        loc,
                    );
                    return false;
                }

                // From I8
                (DataType::I8, DataType::U8) => {
                    //  truncating cast for ints (zero out higher bits)
                    injector.i32_const(0xFF);
                    injector.i32_and();
                }
                (DataType::I8, DataType::I8) => {} // nothing to do
                (DataType::I8, DataType::U16) => {
                    // sign extend
                    injector.i32_extend8_s();
                    //  truncating cast for ints (zero out higher bits)
                    injector.i32_const(0xFFFF);
                    injector.i32_and();
                }
                (DataType::I8, DataType::I16) => {
                    // sign extend
                    injector.i32_extend8_s();
                }
                (DataType::I8, DataType::I32 | DataType::U32) => {
                    // sign extend
                    injector.i32_extend8_s();
                }
                (DataType::I8, DataType::Boolean) => {
                    // "truthy" (if it DOES NOT equal 0)
                    injector.i32_eqz();
                    injector.i32_eqz();
                }
                (DataType::I8, DataType::U64 | DataType::I64) => {
                    injector.i32_extend8_s();
                    injector.i64_extend_i32_s();
                }
                (DataType::I8, DataType::F32) => {
                    injector.i32_extend8_s();
                    injector.f32_convert_i32_s();
                }
                (DataType::I8, DataType::F64) => {
                    injector.i32_extend8_s();
                    injector.f64_convert_i32_s();
                }
                (DataType::I8, _) => {
                    ctx.err.add_internal_error(
                        &format!("unsupported cast from `{done_on}` to `{target}` reached emit"),
                        loc,
                    );
                    return false;
                }

                // From U16
                (DataType::U16, DataType::U8 | DataType::I8) => {
                    //  truncating cast for ints (zero out higher bits)
                    injector.i32_const(0xFF);
                    injector.i32_and();
                }
                (DataType::U16, DataType::U16 | DataType::I16 | DataType::U32 | DataType::I32) => {} // nothing to do
                (DataType::U16, DataType::Boolean) => {
                    // "truthy" (if it DOES NOT equal 0)
                    injector.i32_eqz();
                    injector.i32_eqz();
                }
                (DataType::U16, DataType::U64 | DataType::I64) => {
                    injector.i64_extend_i32_u();
                }
                (DataType::U16, DataType::F32) => {
                    injector.f32_convert_i32_u();
                }
                (DataType::U16, DataType::F64) => {
                    injector.f64_convert_i32_u();
                }
                (DataType::U16, _) => {
                    ctx.err.add_internal_error(
                        &format!("unsupported cast from `{done_on}` to `{target}` reached emit"),
                        loc,
                    );
                    return false;
                }

                // From I16
                (DataType::I16, DataType::U8 | DataType::I8) => {
                    //  truncating cast for ints (zero out higher bits)
                    injector.i32_const(0xFF);
                    injector.i32_and();
                }
                (DataType::I16, DataType::U16 | DataType::I16) => {} // nothing to do
                (DataType::I16, DataType::Boolean) => {
                    // "truthy" (if it DOES NOT equal 0)
                    injector.i32_eqz();
                    injector.i32_eqz();
                }
                (DataType::I16, DataType::I32 | DataType::U32) => {
                    injector.i32_extend16_s();
                }
                (DataType::I16, DataType::U64 | DataType::I64) => {
                    injector.i32_extend16_s();
                    injector.i64_extend_i32_s();
                }
                (DataType::I16, DataType::F32) => {
                    injector.i32_extend16_s();
                    injector.f32_convert_i32_s();
                }
                (DataType::I16, DataType::F64) => {
                    injector.i32_extend16_s();
                    injector.f64_convert_i32_s();
                }
                (DataType::I16, _) => {
                    ctx.err.add_internal_error(
                        &format!("unsupported cast from `{done_on}` to `{target}` reached emit"),
                        loc,
                    );
                    return false;
                }

                // From U32
                (DataType::U32, DataType::U8 | DataType::I8) => {
                    //  truncating cast for ints (zero out higher bits)
                    injector.i32_const(0xFF);
                    injector.i32_and();
                }
                (DataType::U32, DataType::U16 | DataType::I16) => {
                    //  truncating cast for ints (zero out higher bits)
                    injector.i32_const(0xFFFF);
                    injector.i32_and();
                }
                (DataType::U32, DataType::U32 | DataType::I32) => {} // nothing to do
                (DataType::U32, DataType::Boolean) => {
                    // "truthy" (if it DOES NOT equal 0)
                    injector.i32_eqz();
                    injector.i32_eqz();
                }
                (DataType::U32, DataType::U64 | DataType::I64) => {
                    injector.i64_extend_i32_u();
                }
                (DataType::U32, DataType::F32) => {
                    injector.f32_convert_i32_u();
                }
                (DataType::U32, DataType::F64) => {
                    injector.f64_convert_i32_u();
                }
                (DataType::U32, _) => {
                    ctx.err.add_internal_error(
                        &format!("unsupported cast from `{done_on}` to `{target}` reached emit"),
                        loc,
                    );
                    return false;
                }

                // From I32
                (DataType::I32, DataType::U8 | DataType::I8) => {
                    //  truncating cast for ints (zero out higher bits)
                    injector.i32_const(0xFF);
                    injector.i32_and();
                }
                (DataType::I32, DataType::U16 | DataType::I16) => {
                    //  truncating cast for ints (zero out higher bits)
                    injector.i32_const(0xFFFF);
                    injector.i32_and();
                }
                (DataType::I32, DataType::U32 | DataType::I32) => {} // nothing to do
                (DataType::I32, DataType::Boolean) => {
                    // "truthy" (if it DOES NOT equal 0)
                    injector.i32_eqz();
                    injector.i32_eqz();
                }
                (DataType::I32, DataType::U64 | DataType::I64) => {
                    injector.i64_extend_i32_s();
                }
                (DataType::I32, DataType::F32) => {
                    injector.f32_convert_i32_s();
                }
                (DataType::I32, DataType::F64) => {
                    injector.f64_convert_i32_s();
                }
                (DataType::I32, _) => {
                    ctx.err.add_internal_error(
                        &format!("unsupported cast from `{done_on}` to `{target}` reached emit"),
                        loc,
                    );
                    return false;
                }

                // From U64
                (DataType::U64, DataType::U8 | DataType::I8) => {
                    //  truncating cast for ints (zero out higher bits)
                    injector.i64_const(0xFF);
                    injector.i64_and();
                    injector.i32_wrap_i64();
                }
                (DataType::U64, DataType::U16 | DataType::I16) => {
                    //  truncating cast for ints (zero out higher bits)
                    injector.i64_const(0xFFFF);
                    injector.i64_and();
                    injector.i32_wrap_i64();
                }
                (DataType::U64, DataType::U32 | DataType::I32) => {
                    // truncating cast for ints (zero out higher bits)
                    injector.i32_wrap_i64();
                }
                (DataType::U64, DataType::Boolean) => {
                    // "truthy" (if it DOES NOT equal 0)
                    injector.i64_eqz();
                    injector.i32_eqz();
                }
                (DataType::U64, DataType::U64 | DataType::I64) => {} // nothing to do
                (DataType::U64, DataType::F32) => {
                    injector.f32_convert_i64_u();
                }
                (DataType::U64, DataType::F64) => {
                    injector.f64_convert_i64_u();
                }
                (DataType::U64, _) => {
                    ctx.err.add_internal_error(
                        &format!("unsupported cast from `{done_on}` to `{target}` reached emit"),
                        loc,
                    );
                    return false;
                }

                // From I64
                (DataType::I64, DataType::U8 | DataType::I8) => {
                    //  truncating cast for ints (zero out higher bits)
                    injector.i64_const(0xFF);
                    injector.i64_and();
                    injector.i32_wrap_i64();
                }
                (DataType::I64, DataType::U16 | DataType::I16) => {
                    //  truncating cast for ints (zero out higher bits)
                    injector.i64_const(0xFFFF);
                    injector.i64_and();
                    injector.i32_wrap_i64();
                }
                (DataType::I64, DataType::U32 | DataType::I32) => {
                    // truncating cast for ints (zero out higher bits)
                    injector.i32_wrap_i64();
                }
                (DataType::I64, DataType::Boolean) => {
                    // "truthy" (if it DOES NOT equal 0)
                    injector.i64_eqz();
                    injector.i32_eqz();
                }
                (DataType::I64, DataType::U64 | DataType::I64) => {} // nothing to do
                (DataType::I64, DataType::F32) => {
                    injector.f32_convert_i64_s();
                }
                (DataType::I64, DataType::F64) => {
                    injector.f64_convert_i64_s();
                }
                (DataType::I64, _) => {
                    ctx.err.add_internal_error(
                        &format!("unsupported cast from `{done_on}` to `{target}` reached emit"),
                        loc,
                    );
                    return false;
                }

                // From F32
                (DataType::F32, DataType::U8) => {
                    // truncating cast for floats
                    injector.i32_trunc_f32_u();
                    injector.i32_const(0xFF);
                    injector.i32_and();
                }
                (DataType::F32, DataType::I8) => {
                    // truncating cast for floats
                    injector.i32_trunc_f32_s();
                    injector.i32_const(0xFF);
                    injector.i32_and();
                }
                (DataType::F32, DataType::U16) => {
                    // truncating cast for floats
                    injector.i32_trunc_f32_u();
                    injector.i32_const(0xFFFF);
                    injector.i32_and();
                }
                (DataType::F32, DataType::I16) => {
                    // truncating cast for floats
                    injector.i32_trunc_f32_s();
                    injector.i32_const(0xFFFF);
                    injector.i32_and();
                }
                (DataType::F32, DataType::U32) => {
                    injector.i32_trunc_f32_u();
                }
                (DataType::F32, DataType::I32) => {
                    injector.i32_trunc_f32_s();
                }
                (DataType::F32, DataType::Boolean) => {
                    // "truthy" (if it DOES NOT equal 0)
                    injector.f32_const(0f32);
                    injector.f32_eq();
                    injector.i32_eqz();
                }
                (DataType::F32, DataType::U64) => {
                    injector.i64_trunc_f32_u();
                }
                (DataType::F32, DataType::I64) => {
                    injector.i64_trunc_f32_s();
                }
                (DataType::F32, DataType::F32) => {} // nothing to do
                (DataType::F32, DataType::F64) => {
                    injector.f64_promote_f32();
                }
                (DataType::F32, _) => {
                    ctx.err.add_internal_error(
                        &format!("unsupported cast from `{done_on}` to `{target}` reached emit"),
                        loc,
                    );
                    return false;
                }

                // From F64
                (DataType::F64, DataType::U8) => {
                    // truncating cast for floats
                    injector.i32_trunc_f64_u();
                    injector.i32_const(0xFF);
                    injector.i32_and();
                }
                (DataType::F64, DataType::I8) => {
                    // truncating cast for floats
                    injector.i32_trunc_f64_s();
                    injector.i32_const(0xFF);
                    injector.i32_and();
                }
                (DataType::F64, DataType::U16) => {
                    // truncating cast for floats
                    injector.i32_trunc_f64_u();
                    injector.i32_const(0xFFFF);
                    injector.i32_and();
                }
                (DataType::F64, DataType::I16) => {
                    // truncating cast for floats
                    injector.i32_trunc_f64_s();
                    injector.i32_const(0xFFFF);
                    injector.i32_and();
                }
                (DataType::F64, DataType::U32) => {
                    injector.i32_trunc_f64_u();
                }
                (DataType::F64, DataType::I32) => {
                    injector.i32_trunc_f64_s();
                }
                (DataType::F64, DataType::Boolean) => {
                    // "truthy" (if it DOES NOT equal 0)
                    injector.f64_const(0f64);
                    injector.f64_eq();
                    injector.i32_eqz();
                }
                (DataType::F64, DataType::U64) => {
                    injector.i64_trunc_f64_u();
                }
                (DataType::F64, DataType::I64) => {
                    injector.i64_trunc_f64_s();
                }
                (DataType::F64, DataType::F32) => {
                    injector.f32_demote_f64();
                }
                (DataType::F64, DataType::F64) => {} // nothing to do
                (
                    DataType::Boolean,
                    DataType::U8
                    | DataType::I8
                    | DataType::U16
                    | DataType::I16
                    | DataType::I32
                    | DataType::U32,
                ) => {} // nothing to do
                (DataType::F64, _) => {
                    ctx.err.add_internal_error(
                        &format!("unsupported cast from `{done_on}` to `{target}` reached emit"),
                        loc,
                    );
                    return false;
                }
                (from, to) => {
                    ctx.err.add_internal_error(
                        &format!("unsupported cast from `{from}` to `{to}` reached emit"),
                        loc,
                    );
                    return false;
                }
            };
        }
        UnOp::Not => match done_on {
            DataType::U8
            | DataType::I8
            | DataType::U16
            | DataType::I16
            | DataType::U32
            | DataType::I32
            | DataType::Boolean => {
                injector.i32_eqz();
            }
            DataType::U64 | DataType::I64 => {
                injector.i64_eqz();
            }
            DataType::F32 => {
                injector.f32_const(0f32);
                injector.f32_eq();
            }
            DataType::F64 => {
                injector.f64_const(0f64);
                injector.f64_eq();
            }
            DataType::FuncRef | DataType::Str | DataType::Tuple { .. } | DataType::Map { .. } => {
                unimplemented!("We do not support NOT for {done_on}")
            }
            _ => {
                unreachable!("Attempted NOT for {done_on}")
            }
        },
        UnOp::BitwiseNot => {
            match done_on {
                DataType::U8 | DataType::U16 => {
                    // i32.xor(x, -1)
                    injector.i32_const(-1);
                    injector.i32_xor();

                    // should clear out upper bits afterward (since unsigned)!
                    match done_on {
                        DataType::U8 => {
                            injector.i32_const(0xFF);
                            injector.i32_and()
                        }
                        DataType::U16 => {
                            injector.i32_const(0xFFFF);
                            injector.i32_and()
                        }
                        _ => injector,
                    }
                }
                DataType::Boolean
                | DataType::U32
                | DataType::I8
                | DataType::I16
                | DataType::I32 => {
                    injector.i32_const(-1);
                    injector.i32_xor()
                }
                DataType::U64 | DataType::I64 => {
                    injector.i64_const(-1);
                    injector.i64_xor()
                }
                DataType::FuncRef
                | DataType::Str
                | DataType::Tuple { .. }
                | DataType::Map { .. } => {
                    unimplemented!("We do not support bitwise NOT for {done_on}")
                }
                _ => {
                    unreachable!("Attempted bitwise NOT for {done_on}")
                }
            };
        }
    }
    true
}

fn emit_value<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    val: &Value,
    idx: Option<usize>, // optionally specify a specific part of the expression to emit
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    let mut is_success = true;
    match val {
        Value::NumericLiteral { .. } => {
            unreachable!("NumericLiteral must be resolved by the type checker before emission")
        }
        Value::Number { val, .. } => match val {
            NumLit::I8 { val } => {
                injector.u32_const(*val as u32);
                injector.i32_extend8_s();
                is_success &= true;
            }
            NumLit::U8 { val } => {
                injector.u32_const(*val as u32);
                is_success &= true;
            }
            NumLit::I16 { val } => {
                injector.u32_const(*val as u32);
                injector.i32_extend16_s();
                is_success &= true;
            }
            NumLit::U16 { val } => {
                injector.u32_const(*val as u32);
                is_success &= true;
            }
            NumLit::U32 { val } => {
                injector.u32_const(*val);
                is_success &= true;
            }
            NumLit::I32 { val } => {
                injector.i32_const(*val);
                is_success &= true;
            }
            NumLit::U64 { val } => {
                injector.u64_const(*val);
                is_success &= true;
            }
            NumLit::I64 { val } => {
                injector.i64_const(*val);
                is_success &= true;
            }
            NumLit::F32 { val } => {
                injector.f32_const(*val);
                is_success &= true;
            }
            NumLit::F64 { val } => {
                injector.f64_const(*val);
                is_success &= true;
            }
        },
        Value::Str { val, .. } => {
            // At this point the String has been emitted into the Wasm module!
            // See: InitGenerator::visit_value()
            // This is to avoid having to have access to the app_wasm.data here.
            // If this were required, we would have 2 mutable references to app_iter
            // when emitting for VisitingEmitter (won't work for Rust):
            // 1. app_iter.app_wasm.data
            // 2. app_iter

            if let Some(str_addr) = ctx.mem_allocator.emitted_strings.get(val) {
                let to_emit = if ctx.in_map_op {
                    // If in the context of a map operation, we will likely have to send
                    // this emitted string over to the MapLibrary through interfacing
                    // with its memory. Let's save this string's address in the MapLibAdapter
                    // to enable this logic.
                    ctx.map_lib_adapter.curr_str_offset = Some(str_addr.mem_offset as u32);
                    ctx.map_lib_adapter.curr_str_len = Some(str_addr.len as u32);

                    vec![MAP_LIB_MEM_OFFSET, str_addr.len as u32]
                } else {
                    vec![str_addr.mem_offset as u32, str_addr.len as u32]
                };
                // emit Wasm instructions for the memory address and string length
                if let Some(idx) = idx {
                    injector.u32_const(to_emit[idx]);
                } else {
                    for i in to_emit.iter() {
                        injector.u32_const(*i);
                    }
                }
                is_success &= true;
            } else {
                unreachable!(
                    "{} String has not been emitted yet for value: '{val}'!",
                    ctx.err_msg
                );
            }
        }
        Value::Bytes { addr, len, .. } => {
            let to_emit = [*addr, *len];
            if let Some(idx) = idx {
                injector.u32_const(to_emit[idx]);
            } else {
                for i in to_emit.iter() {
                    injector.u32_const(*i);
                }
            }
            is_success &= true;
        }
        Value::Tuple { vals, .. } => {
            for val in vals.iter() {
                is_success &= emit_expr(val, None, strategy, injector, ctx);
            }
        }
        Value::Boolean { val, .. } => {
            // "In a boolean context, such as a br_if condition, any non-zero value is interpreted as true
            // and 0 is interpreted as false."
            // https://github.com/sunfishcode/wasm-reference-manual/blob/master/WebAssembly.md#booleans
            if *val {
                // insert true (non-zero)
                injector.i32_const(1);
            } else {
                // insert false (zero)
                injector.i32_const(0);
            }
            is_success &= true;
        }
        Value::U32U32Map { .. } => unreachable!(
            "{} \
            `emit_value` shouldn't be called with a U32U32Map type...should already be handled!",
            ctx.err_msg
        ),
    }
    is_success
}

// =============================================================
// ==================== Tuple access helpers ===================
// =============================================================

/// Walk a chain of TupleGet nodes to the root VarId, collecting indices along the way.
/// Returns `(root_var_name, [outermost_idx, ..., innermost_idx])`.
/// E.g. `b.1.0` → `("b", [1, 0])`.
fn collect_tuple_get_chain(expr: &Expr) -> (String, Vec<u32>) {
    match expr {
        Expr::TupleGet { tuple, index, .. } => {
            let (name, mut indices) = collect_tuple_get_chain(tuple);
            indices.push(*index);
            (name, indices)
        }
        Expr::VarId { name, .. } => (name.clone(), vec![]),
        _ => unreachable!("TupleGet chain must terminate at a VarId"),
    }
}

/// Given the root type and a sequence of indices, compute the (wasm_start, wasm_count)
/// range within the root variable's flattened wasm-type address list.
fn resolve_tuple_access_range(ty: &DataType, indices: &[u32]) -> (usize, usize) {
    let mut wasm_start = 0usize;
    let mut current_ty = ty.clone();

    for &index in indices {
        let DataType::Tuple { ty_info } = &current_ty else {
            unreachable!(
                "Expected Tuple type at each step of TupleGet chain, got {:?}",
                current_ty
            );
        };
        for elem_ty in &ty_info[..index as usize] {
            wasm_start += elem_ty.to_wasm_type().len();
        }
        current_ty = ty_info[index as usize].clone();
    }

    let wasm_count = current_ty.to_wasm_type().len();
    (wasm_start, wasm_count)
}

/// Look up the type of the element accessed by a TupleGet expression.
fn get_tuple_element_type(expr: &Expr, ctx: &mut EmitCtx) -> DataType {
    let (root_name, indices) = collect_tuple_get_chain(expr);
    let Some(Record::Var { ty, .. }) = ctx.table.lookup_var(&root_name, true) else {
        unreachable!("unknown variable in TupleGet: {}", root_name);
    };
    let root_ty = ty.clone();
    let mut current_ty = root_ty;
    for &index in &indices {
        let DataType::Tuple { ty_info } = &current_ty else {
            unreachable!("Expected Tuple type at TupleGet step");
        };
        current_ty = ty_info[index as usize].clone();
    }
    current_ty
}

/// Compute the byte offset and element type when walking a chain of indices into a tuple.
fn resolve_tuple_byte_offset(ty: &DataType, indices: &[u32]) -> (u32, DataType) {
    let mut byte_offset = 0u32;
    let mut current_ty = ty.clone();
    for &index in indices {
        let DataType::Tuple { ty_info } = &current_ty else {
            unreachable!(
                "Expected Tuple type at each step of TupleGet chain, got {:?}",
                current_ty
            );
        };
        for elem_ty in &ty_info[..index as usize] {
            byte_offset += elem_ty.num_bytes().unwrap_or(0) as u32;
        }
        current_ty = ty_info[index as usize].clone();
    }
    (byte_offset, current_ty)
}

/// Emit the value of a `TupleGet` expression: push only the wasm values for the
/// accessed element onto the stack.
fn emit_tuple_get<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    expr: &Expr,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    let (root_name, indices) = collect_tuple_get_chain(expr);

    let (root_ty, root_addrs) = {
        let Some(Record::Var { ty, addr, .. }) = ctx.table.lookup_var(&root_name, true) else {
            unreachable!("unknown variable in TupleGet: {}", root_name);
        };
        let addrs = addr.clone().unwrap_or_default();
        (ty.clone(), addrs)
    };

    if root_addrs.is_empty() {
        unreachable!("TupleGet on variable '{}' has no address", root_name);
    }

    match &root_addrs[0] {
        VarAddr::MemLoc {
            mem_id, var_offset, ..
        } => {
            // A single MemLoc covers the whole tuple variable. Compute the byte
            // offset to the specific element and load just that element.
            let mem_id = *mem_id;
            let base_offset = *var_offset;
            let (byte_offset, elem_ty) = resolve_tuple_byte_offset(&root_ty, &indices);
            ctx.mem_allocator.get_from_mem(
                mem_id,
                &elem_ty,
                base_offset + byte_offset,
                ctx.table,
                injector,
            );
        }
        VarAddr::Local { .. } | VarAddr::Global { .. } => {
            // One addr entry per WASM element; skip to the right one.
            let (wasm_start, wasm_count) = resolve_tuple_access_range(&root_ty, &indices);
            for addr in root_addrs.iter().skip(wasm_start).take(wasm_count) {
                match addr {
                    VarAddr::Local { addr } => injector.local_get(LocalID(*addr)),
                    VarAddr::Global { addr } => injector.global_get(GlobalID(*addr)),
                    _ => unreachable!(),
                };
            }
        }
        other => unreachable!("unexpected address type for tuple element: {:?}", other),
    }

    true
}

fn emit_map_get<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    expr: &Expr,
    strategy: InjectStrategy,
    injector: &mut T,
    ctx: &mut EmitCtx,
) -> bool {
    ctx.in_map_op = true;
    if let Expr::MapGet { map, key, .. } = expr {
        return match get_map_info(map, ctx) {
            Some((map_addr, key_ty, val_ty)) => {
                match map_addr {
                    VarAddr::MapId { addr } => {
                        injector.u32_const(addr);
                    }
                    VarAddr::Local { addr } => {
                        injector.local_get(LocalID(addr));
                    }
                    VarAddr::MemLoc {
                        mem_id,
                        ty,
                        var_offset,
                    } => {
                        assert!(matches!(ty, DataType::Map { .. }));
                        // Get the map_id from memory!
                        ctx.mem_allocator.get_from_mem(
                            mem_id,
                            &DataType::I32,
                            var_offset,
                            ctx.table,
                            injector,
                        );
                    }
                    other => unreachable!("Did not expect this address type: {:?}", other),
                };
                emit_expr(key.as_ref(), None, strategy, injector, ctx);
                ctx.map_lib_adapter.map_get(
                    key_ty,
                    val_ty,
                    injector,
                    ctx.utils_adapter,
                    ctx.mem_allocator,
                    ctx.err,
                );
                true
            }
            None => false,
        };
    }
    unreachable!(
        "{} \
            Wrong statement type, should be `map_get`",
        ctx.err_msg
    );
}
fn get_map_info(name: &str, ctx: &mut EmitCtx) -> Option<(VarAddr, DataType, DataType)> {
    let Some(Record::Var { ty, addr, .. }) = ctx.table.lookup_var(name, true) else {
        unreachable!("unexpected type");
    };

    if let Some(addrs) = addr {
        let addr = addrs.first().unwrap();
        if !matches!(
            addr,
            VarAddr::MapId { .. } | VarAddr::Local { .. } | VarAddr::MemLoc { .. }
        ) {
            assert_eq!(addrs.len(), 1);
            unreachable!("We don't support map locations being stored in addresses other than Local or constant MapId --> {}:{:?}", name, addr)
        }
        if let DataType::Map {
            key_ty: k,
            val_ty: v,
        } = ty
        {
            let key_ty = *k.clone();
            let val_ty = *v.clone();
            Some((addr.clone(), key_ty, val_ty))
        } else {
            unreachable!(
                "Incorrect DataType, expected Map, found: {:?}",
                addr.clone()
            );
        }
    } else {
        unreachable!("map ID address not set yet.");
    }
}

pub fn emit_stack_vals<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    created_stack_vals: &[(String, usize)],
    injector: &mut T,
    ctx: &mut EmitCtx,
) {
    for (_param_name, param_rec_id) in created_stack_vals.iter() {
        emit_stack_val(*param_rec_id, injector, ctx);
    }
}
pub fn emit_stack_val<'ir, T: Opcode<'ir> + MacroOpcode<'ir> + AddLocal>(
    param_rec_id: usize,
    injector: &mut T,
    ctx: &mut EmitCtx,
) {
    let param_rec = ctx.table.get_record_mut(param_rec_id);
    if let Some(Record::Var {
        addr: Some(addrs), ..
    }) = param_rec
    {
        let VarAddr::Local { addr } = addrs.first().unwrap() else {
            assert_eq!(addrs.len(), 1);
            panic!("arg address should be represented with a single address")
        };
        // Inject at tracker.orig_instr_idx to make sure that this actually emits the args
        // for the instrumented instruction right before that instruction is called!
        injector.local_get(LocalID(*addr));
    } else {
        unreachable!(
            "{} Could not emit parameters, something went wrong...",
            ctx.err_msg
        );
    }
}
