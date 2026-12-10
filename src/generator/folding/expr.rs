#![allow(clippy::too_many_arguments)]

use crate::common::error::ErrorGen;
use crate::emitter::memory_allocator::StringAddr;
use crate::emitter::rewriting::rules::data_segments::{
    get_active_data_len, get_active_data_start, get_page_size_of, mem_id_exists,
};
use crate::lang_features::libraries::registry::WasmRegistry;
use crate::lang_features::type_utils::strings::StringUtils;
use crate::parser::intrinsics::{
    ActiveDataLen, ActiveDataStart, BytesAddr, BytesLen, Intrinsic, Memid, MemSize, Namespace,
    PageSize, ReceiverClass, StrAddr, StrContains, StrEndsWith, StrLen, StrStartsWith,
};
use crate::parser::types::Definition::User;
use crate::parser::types::{
    expr_to_value, expr_to_wasm_val, BinOp, CallKind, DataType, Definition, Expr, Location, NumLit,
    UnOp, Value,
};
use crate::verifier::types::Record::Var;
use crate::verifier::types::{Record, SymbolTable};
use std::collections::HashMap;
use std::ops::{Add, Div, Mul, Rem, Sub};
use wirm::ir::id::MemoryID;
use wirm::Module;

// =======================================
// = Constant Propagation via ExprFolder =
// =======================================

fn zero(ty: &DataType, loc: Option<Location>) -> Expr {
    let val = match ty {
        DataType::U8 => Value::gen_u8(0),
        DataType::I8 => Value::gen_i8(0),
        DataType::U16 => Value::gen_u16(0),
        DataType::I16 => Value::gen_i16(0),
        DataType::U32 => Value::gen_u32(0),
        DataType::I32 => Value::gen_i32(0),
        DataType::U64 => Value::gen_u64(0),
        DataType::I64 => Value::gen_i64(0),
        _ => Value::gen_u32(0),
    };
    Expr::Primitive { val, loc }
}

pub struct ExprFolder<'a, 'ir> {
    registry: &'a mut WasmRegistry,
    emitted_strings: &'a HashMap<String, StringAddr>,
    as_monitor_module: bool,
    curr_loc: Option<Location>,
    app_wasm: &'a Module<'ir>,
}
impl<'a, 'ir> ExprFolder<'a, 'ir> {
    pub fn fold_expr(
        expr: &Expr,
        registry: &'a mut WasmRegistry,
        as_monitor_module: bool,
        table: &SymbolTable,
        emitted_strings: &'a HashMap<String, StringAddr>,
        app_wasm: &'a Module<'ir>,
        err: &mut ErrorGen,
    ) -> Expr {
        let mut instance = Self {
            registry,
            emitted_strings,
            as_monitor_module,
            curr_loc: None,
            app_wasm,
        };
        instance.fold_expr_inner(expr, table, err)
    }
    /// Check whether an already-folded expression is a boolean constant.
    /// Does not perform any folding — call `fold_expr` first if needed.
    pub fn get_single_bool(expr: &Expr) -> Option<bool> {
        match expr {
            Expr::Primitive {
                val: Value::Boolean { val },
                ..
            } => Some(*val),
            _ => None,
        }
    }
    fn fold_expr_inner(&mut self, expr: &Expr, table: &SymbolTable, err: &mut ErrorGen) -> Expr {
        self.curr_loc = expr.loc().clone();

        match *expr {
            Expr::UnOp { .. } => self.fold_unop(expr, table, err),
            Expr::BinOp { .. } => self.fold_binop(expr, table, err),
            Expr::Ternary { .. } => self.fold_ternary(expr, table, err),
            Expr::Call { .. } => self.fold_call(expr, table, err),
            Expr::VarId { .. } => self.fold_var_id(expr, table),
            Expr::Primitive { .. } => self.fold_primitive(expr, table, err),
            Expr::MapGet { .. } => self.fold_map_get(expr, table, err),
            Expr::TupleGet { .. } => self.fold_tuple_get(expr, table, err),
        }
    }

    /// Fold a `var.method(...)` call where `var` constant-folded to a
    /// primitive value. Used by `fold_call` when the kind is TypeUtil.
    fn fold_type_utils_call(
        &mut self,
        receiver_var: &str,
        receiver_ty: &DataType,
        fn_target: &Expr,
        args: &[Expr],
        loc: &Option<Location>,
        table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Option<Expr> {
        // Try to constant-fold the receiver var. If it's not a primitive we
        // bail and the caller leaves the call alone for the emitter to
        // handle dynamically.
        let Expr::Primitive { val, .. } = self.fold_expr_inner(
            &Expr::VarId {
                definition: User,
                name: receiver_var.to_string(),
                loc: loc.clone(),
            },
            table,
            err,
        ) else {
            return None;
        };

        let Expr::VarId {
            name: func_name, ..
        } = fn_target
        else {
            err.add_internal_error(
                &format!("Expected a name expression, got: {:?}", fn_target),
                loc,
            );
            return None;
        };

        let mut arg_vals = vec![];
        for arg in args.iter() {
            let new_arg = self.fold_expr_inner(arg, table, err);
            if let Some(new_arg) = expr_to_value(&new_arg) {
                arg_vals.push(new_arg);
            } else {
                err.add_internal_error(
                    &format!("couldn't convert to a primitive value: {:?}", new_arg),
                    loc,
                );
            }
        }
        match lookup_method_fold(receiver_ty, func_name) {
            Some(m) => Some(m.fold(self, &val, &arg_vals, loc, err)),
            None => unreachable!("Utility functions not supported for type: {receiver_ty}"),
        }
    }

    /// Statically evaluate an `@static lib.method(...)` call (only used in
    /// the bytecode-rewriting target — for monitor modules we keep the call
    /// as an injected helper).
    fn fold_static_lib_call(
        &mut self,
        lib_name: &str,
        rec_id: usize,
        fn_target: &Expr,
        args: &[Expr],
        loc: &Option<Location>,
        table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Expr {
        let Expr::VarId {
            name: func_name, ..
        } = fn_target
        else {
            err.add_internal_error(
                &format!("Expected a name expression, got: {:?}", fn_target),
                loc,
            );
            return self.unchanged_call(fn_target, args, loc, table, err);
        };

        let mut arg_vals = vec![];
        for arg in args.iter() {
            let new_arg = self.fold_expr_inner(arg, table, err);
            if let Some(new_arg) = expr_to_wasm_val(&new_arg) {
                arg_vals.push(new_arg);
            } else {
                err.add_internal_error(
                    &format!("couldn't convert to a Wasm value: {:?}", new_arg),
                    loc,
                );
            }
        }

        // Recover the call's return-type list from the resolved LibFn record.
        let mut results = match table.get_record(rec_id) {
            Some(Record::LibFn { results, .. }) => results
                .first()
                .map(|ty| ty.to_default_values())
                .unwrap_or_default(),
            _ => {
                err.add_internal_error(
                    "CallKind::Lib resolved to non-LibFn record at fold time",
                    loc,
                );
                return self.unchanged_call(fn_target, args, loc, table, err);
            }
        };

        if let Some(svc) = self.registry.get_mut(lib_name) {
            svc.call(lib_name, func_name, &arg_vals, &mut results, err);
        } else {
            err.add_internal_error(
                &format!("could not find the wasm service for lib: {lib_name}"),
                loc,
            );
        }

        if results.len() > 1 {
            todo!("we don't support multiple return values yet!")
        }

        if let Some(res) = results.first() {
            Expr::Primitive {
                val: Value::from(res),
                loc: loc.clone(),
            }
        } else {
            Expr::empty_tuple(loc)
        }
    }

    /// Fallback when a fold helper bails: rebuild the Call with folded args
    /// but no constant-folding result. Used by error paths.
    fn unchanged_call(
        &mut self,
        fn_target: &Expr,
        args: &[Expr],
        loc: &Option<Location>,
        table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Expr {
        let folded_args = args
            .iter()
            .map(|a| self.fold_expr_inner(a, table, err))
            .collect();
        Expr::Call {
            fn_target: Box::new(fn_target.clone()),
            args: folded_args,
            kind: CallKind::pending(),
            loc: loc.clone(),
        }
    }

    fn fold_binop(&mut self, binop: &Expr, table: &SymbolTable, err: &mut ErrorGen) -> Expr {
        self.curr_loc = binop.loc().clone();
        if let Expr::BinOp {
            lhs,
            op,
            rhs,
            done_on,
            loc,
        } = &binop
        {
            let lhs = self.fold_expr_inner(lhs, table, err);
            let rhs = self.fold_expr_inner(rhs, table, err);
            match op {
                BinOp::And => {
                    let (lhs_val, rhs_val) = self.get_bool(&lhs, &rhs);
                    return if let Some(lhs_bool) = lhs_val {
                        if let Some(rhs_bool) = rhs_val {
                            // both are boolean primitives
                            return Expr::Primitive {
                                val: Value::Boolean {
                                    val: lhs_bool && rhs_bool,
                                },
                                loc: None,
                            };
                        }
                        // only lhs is boolean primitive
                        // - if it's a true,  can drop it
                        // - if it's a false, this expression is false
                        if lhs_bool {
                            rhs
                        } else {
                            Expr::Primitive {
                                val: Value::Boolean { val: false },
                                loc: None,
                            }
                        }
                    } else {
                        // lhs is not a primitive
                        if let Some(rhs_bool) = rhs_val {
                            // only rhs is boolean primitive
                            // - if it's a true,  can drop it
                            // - if it's a false, this expression is false
                            if rhs_bool {
                                lhs
                            } else {
                                Expr::Primitive {
                                    val: Value::Boolean { val: false },
                                    loc: None,
                                }
                            }
                        } else {
                            // rhs is not a primitive
                            // return folded lhs/rhs
                            Expr::BinOp {
                                lhs: Box::new(lhs),
                                op: BinOp::And,
                                rhs: Box::new(rhs),
                                done_on: done_on.clone(),
                                loc: None,
                            }
                        }
                    };
                }
                BinOp::Or => {
                    let (lhs_val, rhs_val) = self.get_bool(&lhs, &rhs);
                    return if let Some(lhs_bool) = lhs_val {
                        if let Some(rhs_bool) = rhs_val {
                            // both are boolean primitives
                            return Expr::Primitive {
                                val: Value::Boolean {
                                    val: lhs_bool || rhs_bool,
                                },
                                loc: None,
                            };
                        }
                        // only lhs is boolean primitive
                        // - if it's a false, can drop it
                        // - if it's a true,  this expression is true
                        if lhs_bool {
                            Expr::Primitive {
                                val: Value::Boolean { val: true },
                                loc: None,
                            }
                        } else {
                            rhs
                        }
                    } else {
                        // lhs is not a primitive
                        if let Some(rhs_bool) = rhs_val {
                            // only rhs is boolean primitive
                            // - if it's a true,  this expression is true
                            // - if it's a false, can drop it
                            if rhs_bool {
                                Expr::Primitive {
                                    val: Value::Boolean { val: true },
                                    loc: None,
                                }
                            } else {
                                lhs
                            }
                        } else {
                            // rhs is not a primitive
                            // return folded lhs/rhs
                            Expr::BinOp {
                                lhs: Box::new(lhs),
                                op: BinOp::Or,
                                rhs: Box::new(rhs),
                                done_on: Some(DataType::I32),
                                loc: None,
                            }
                        }
                    };
                }
                BinOp::EQ => {
                    let (lhs_val, rhs_val) = self.get_bool(&lhs, &rhs);
                    if let Some(res) = self.fold_bools(&lhs_val, &rhs_val, op) {
                        return res;
                    }
                    if let Some(done_on) = done_on {
                        if let Some(res) = self.fold_numeric_binop(&lhs, &rhs, op, done_on, err) {
                            return res;
                        }
                    }
                    let (lhs_val, rhs_val) = self.get_str(&lhs, &rhs);
                    if let Some(res) = self.fold_strings(&lhs_val, &rhs_val, op) {
                        return res;
                    }

                    if self.is_str(&lhs, table) && self.is_str(&rhs, table) {
                        // Otherwise, replace with a call to strcmp!
                        return Expr::Call {
                            fn_target: Box::new(Expr::VarId {
                                definition: Definition::CompilerDynamic,
                                name: "strcmp".to_string(),
                                loc: None,
                            }),
                            args: vec![lhs, rhs],
                            kind: table.resolve_global_call("strcmp"),
                            loc: loc.clone(),
                        };
                    }
                }
                BinOp::NE => {
                    let (lhs_val, rhs_val) = self.get_bool(&lhs, &rhs);
                    if let Some(res) = self.fold_bools(&lhs_val, &rhs_val, op) {
                        return res;
                    }
                    if let Some(done_on) = done_on {
                        if let Some(res) = self.fold_numeric_binop(&lhs, &rhs, op, done_on, err) {
                            return res;
                        }
                    }
                    let (lhs_val, rhs_val) = self.get_str(&lhs, &rhs);
                    if let Some(res) = self.fold_strings(&lhs_val, &rhs_val, op) {
                        return res;
                    }

                    if self.is_str(&lhs, table) && self.is_str(&rhs, table) {
                        // Otherwise, replace with a call to strcmp!
                        return Expr::UnOp {
                            op: UnOp::Not,
                            expr: Box::new(Expr::Call {
                                fn_target: Box::new(Expr::VarId {
                                    definition: Definition::CompilerDynamic,
                                    name: "strcmp".to_string(),
                                    loc: None,
                                }),
                                args: vec![lhs, rhs],
                                kind: table.resolve_global_call("strcmp"),
                                loc: None,
                            }),
                            done_on: Some(DataType::I32),
                            loc: loc.clone(),
                        };
                    }
                }
                BinOp::GE
                | BinOp::GT
                | BinOp::LE
                | BinOp::LT
                | BinOp::Add
                | BinOp::Subtract
                | BinOp::Multiply
                | BinOp::Divide
                | BinOp::Modulo
                | BinOp::LShift
                | BinOp::RShift
                | BinOp::BitAnd
                | BinOp::BitOr
                | BinOp::BitXor => {
                    if let Some(done_on) = done_on {
                        if let Some(res) = self.fold_numeric_binop(&lhs, &rhs, op, done_on, err) {
                            return res;
                        }
                    }
                }
            }
            // Could not fold the operation — return a reconstructed BinOp with the
            // sub-expressions folded. This is important: returning `binop.clone()` here
            // would discard the locally folded `lhs`/`rhs` and leave compiler-static
            // VarIds (e.g. `fid`) unresolved inside nested expressions like map keys.
            return Expr::BinOp {
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                op: op.clone(),
                done_on: done_on.clone(),
                loc: loc.clone(),
            };
        }

        binop.clone()
    }

    fn is_str(&mut self, expr: &Expr, table: &SymbolTable) -> bool {
        self.curr_loc = expr.loc().clone();
        match expr {
            Expr::VarId { name, .. } => {
                if let Some(Var { ty, .. }) = table.lookup_var(name, false) {
                    matches!(ty, DataType::Str)
                } else {
                    false
                }
            }
            Expr::Primitive {
                val: Value::Str { .. },
                ..
            } => true,
            Expr::Call { fn_target, .. } => {
                if let Expr::VarId { name, .. } = fn_target.as_ref() {
                    if let Some(Record::Fn { ret_ty, .. }) = table.lookup_fn(name, false) {
                        matches!(ret_ty, DataType::Str)
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn fold_map_get(&mut self, expr: &Expr, table: &SymbolTable, err: &mut ErrorGen) -> Expr {
        self.curr_loc = expr.loc().clone();
        if let Expr::MapGet { map, key, .. } = &expr {
            let key = self.fold_expr_inner(key, table, err);
            return Expr::MapGet {
                map: map.clone(),
                key: Box::new(key),
                loc: None,
            };
        }
        expr.clone()
    }

    fn fold_tuple_get(&mut self, expr: &Expr, table: &SymbolTable, err: &mut ErrorGen) -> Expr {
        self.curr_loc = expr.loc().clone();
        if let Expr::TupleGet { tuple, index, loc } = expr {
            let folded_tuple = self.fold_expr_inner(tuple, table, err);
            return Expr::TupleGet {
                tuple: Box::new(folded_tuple),
                index: *index,
                loc: loc.clone(),
            };
        }
        expr.clone()
    }

    // similar to the logic of fold_binop
    fn fold_unop(&mut self, unop: &Expr, table: &SymbolTable, err: &mut ErrorGen) -> Expr {
        self.curr_loc = unop.loc().clone();
        if let Expr::UnOp {
            op, expr, done_on, ..
        } = &unop
        {
            let expr = self.fold_expr_inner(expr, table, err);
            return match op {
                UnOp::Cast { target } => match &expr {
                    Expr::Primitive { val, .. } => {
                        let mut casted = val.clone();
                        match casted.do_explicit_cast(target) {
                            Ok(()) => Expr::Primitive {
                                val: casted,
                                loc: None,
                            },
                            Err(_) => Expr::UnOp {
                                op: UnOp::Cast {
                                    target: target.clone(),
                                },
                                expr: Box::new(expr),
                                done_on: done_on.clone(),
                                loc: None,
                            },
                        }
                    }
                    Expr::UnOp { .. }
                    | Expr::Ternary { .. }
                    | Expr::BinOp { .. }
                    | Expr::Call { .. }
                    | Expr::VarId { .. }
                    | Expr::MapGet { .. }
                    | Expr::TupleGet { .. } => Expr::UnOp {
                        op: UnOp::Cast {
                            target: target.clone(),
                        },
                        expr: Box::new(expr),
                        done_on: done_on.clone(),
                        loc: None,
                    },
                },
                UnOp::Not => {
                    let expr_val = self.get_single_bool_inner(&expr);
                    if let Some(expr_bool) = expr_val {
                        Expr::Primitive {
                            val: Value::Boolean { val: !expr_bool },
                            loc: None,
                        }
                    } else {
                        return Expr::UnOp {
                            op: UnOp::Not,
                            expr: Box::new(expr),
                            done_on: done_on.clone(),
                            loc: None,
                        };
                    }
                }
                UnOp::BitwiseNot => {
                    if let Some(res) = done_on
                        .as_ref()
                        .and_then(|done_on| self.fold_numeric_unop(&expr, op, done_on, err))
                    {
                        res
                    } else {
                        Expr::UnOp {
                            op: UnOp::BitwiseNot,
                            expr: Box::new(expr),
                            done_on: done_on.clone(),
                            loc: None,
                        }
                    }
                }
            };
        }

        unop.to_owned()
    }

    fn fold_bools(
        &mut self,
        lhs_val: &Option<bool>,
        rhs_val: &Option<bool>,
        op: &BinOp,
    ) -> Option<Expr> {
        if let Some(lhs_bool) = lhs_val {
            if let Some(rhs_bool) = rhs_val {
                return match op {
                    BinOp::EQ => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_bool == rhs_bool,
                        },
                        loc: None,
                    }),
                    BinOp::NE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_bool != rhs_bool,
                        },
                        loc: None,
                    }),
                    _ => None,
                };
            }
        }
        None
    }

    fn fold_numeric_binop(
        &mut self,
        lhs: &Expr,
        rhs: &Expr,
        op: &BinOp,
        done_on: &DataType,
        err: &mut ErrorGen,
    ) -> Option<Expr> {
        let (lhs_val, rhs_val) = self.get_i32s(lhs, rhs);
        if let Some(res) = self.fold_i32s_binop(&lhs_val, &rhs_val, op, err) {
            return Some(res);
        }
        let (lhs_val, rhs_val) = self.get_u32s(lhs, rhs);
        if let Some(res) = self.fold_u32s_binop(&lhs_val, &rhs_val, op, done_on, err) {
            return Some(res);
        }
        let (lhs_val, rhs_val) = self.get_i64s(lhs, rhs);
        if let Some(res) = self.fold_i64s_binop(&lhs_val, &rhs_val, op, err) {
            return Some(res);
        }
        let (lhs_val, rhs_val) = self.get_u64s(lhs, rhs);
        if let Some(res) = self.fold_u64s_binop(&lhs_val, &rhs_val, op, err) {
            return Some(res);
        }
        let (lhs_val, rhs_val) = self.get_f32s(lhs, rhs);
        if let Some(res) = self.fold_f32s_binop(&lhs_val, &rhs_val, op, err) {
            return Some(res);
        }
        let (lhs_val, rhs_val) = self.get_f64s(lhs, rhs);
        if let Some(res) = self.fold_f64s_binop(&lhs_val, &rhs_val, op, err) {
            return Some(res);
        }
        None
    }

    fn fold_i32s_binop(
        &mut self,
        lhs_val: &Option<i32>,
        rhs_val: &Option<i32>,
        op: &BinOp,
        err: &mut ErrorGen,
    ) -> Option<Expr> {
        if let Some(lhs_int) = lhs_val {
            if let Some(rhs_int) = rhs_val {
                return match op {
                    BinOp::EQ => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int == rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::NE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int != rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::GE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int >= rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::GT => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int > rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::LE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int <= rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::LT => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int < rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::Add => Some(Expr::Primitive {
                        val: Value::gen_u32(lhs_int.wrapping_add(*rhs_int) as u32),
                        loc: None,
                    }),
                    BinOp::Subtract => Some(Expr::Primitive {
                        val: Value::gen_u32(lhs_int.wrapping_sub(*rhs_int) as u32),
                        loc: None,
                    }),
                    BinOp::Multiply => Some(Expr::Primitive {
                        val: Value::gen_u32(lhs_int.wrapping_mul(*rhs_int) as u32),
                        loc: None,
                    }),
                    BinOp::Divide => {
                        if *rhs_int == 0 {
                            err.div_by_zero(self.curr_loc.clone());
                            return Some(zero(&DataType::U32, None));
                        }
                        Some(Expr::Primitive {
                            val: Value::gen_u32(lhs_int.wrapping_div(*rhs_int) as u32),
                            loc: None,
                        })
                    }
                    BinOp::Modulo => {
                        if *rhs_int == 0 {
                            err.div_by_zero(self.curr_loc.clone());
                            return Some(zero(&DataType::U32, None));
                        }
                        Some(Expr::Primitive {
                            val: Value::gen_u32((lhs_int % rhs_int) as u32),
                            loc: None,
                        })
                    }
                    BinOp::LShift => Some(Expr::Primitive {
                        val: Value::gen_u32((lhs_int << rhs_int) as u32),
                        loc: None,
                    }),
                    BinOp::RShift => Some(Expr::Primitive {
                        val: Value::gen_u32((lhs_int >> rhs_int) as u32),
                        loc: None,
                    }),
                    BinOp::BitAnd => Some(Expr::Primitive {
                        val: Value::gen_u32((lhs_int & rhs_int) as u32),
                        loc: None,
                    }),
                    BinOp::BitOr => Some(Expr::Primitive {
                        val: Value::gen_u32((lhs_int | rhs_int) as u32),
                        loc: None,
                    }),
                    BinOp::BitXor => Some(Expr::Primitive {
                        val: Value::gen_u32((lhs_int ^ rhs_int) as u32),
                        loc: None,
                    }),
                    _ => None,
                };
            }
        }
        None
    }
    fn fold_u32s_binop(
        &mut self,
        lhs_val: &Option<u32>,
        rhs_val: &Option<u32>,
        op: &BinOp,
        done_on: &DataType,
        err: &mut ErrorGen,
    ) -> Option<Expr> {
        if let Some(lhs_int) = lhs_val {
            if let Some(rhs_int) = rhs_val {
                return match op {
                    BinOp::EQ => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int == rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::NE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int != rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::GE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int >= rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::GT => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int > rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::LE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int <= rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::LT => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int < rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::Add => {
                        // handle what's represented as u32s in the compiler
                        match done_on {
                            DataType::U8 => Some(Expr::Primitive {
                                val: Value::gen_u8((*lhs_int as u8).wrapping_add(*rhs_int as u8)),
                                loc: None,
                            }),
                            DataType::I8 => Some(Expr::Primitive {
                                val: Value::gen_i8((*lhs_int as i8).wrapping_add(*rhs_int as i8)),
                                loc: None,
                            }),
                            DataType::U16 => Some(Expr::Primitive {
                                val: Value::gen_u16(
                                    (*lhs_int as u16).wrapping_add(*rhs_int as u16),
                                ),
                                loc: None,
                            }),
                            DataType::I16 => Some(Expr::Primitive {
                                val: Value::gen_i16(
                                    (*lhs_int as i16).wrapping_add(*rhs_int as i16),
                                ),
                                loc: None,
                            }),
                            DataType::U32 => Some(Expr::Primitive {
                                val: Value::gen_u32(lhs_int.wrapping_add(*rhs_int)),
                                loc: None,
                            }),
                            _ => unreachable!(),
                        }
                    }
                    BinOp::Subtract => {
                        // handle what's represented as u32s in the compiler
                        match done_on {
                            DataType::U8 => Some(Expr::Primitive {
                                val: Value::gen_u8((*lhs_int as u8).wrapping_sub(*rhs_int as u8)),
                                loc: None,
                            }),
                            DataType::I8 => Some(Expr::Primitive {
                                val: Value::gen_i8((*lhs_int as i8).wrapping_sub(*rhs_int as i8)),
                                loc: None,
                            }),
                            DataType::U16 => Some(Expr::Primitive {
                                val: Value::gen_u16(
                                    (*lhs_int as u16).wrapping_sub(*rhs_int as u16),
                                ),
                                loc: None,
                            }),
                            DataType::I16 => Some(Expr::Primitive {
                                val: Value::gen_i16(
                                    (*lhs_int as i16).wrapping_sub(*rhs_int as i16),
                                ),
                                loc: None,
                            }),
                            DataType::U32 => Some(Expr::Primitive {
                                val: Value::gen_u32(lhs_int.wrapping_sub(*rhs_int)),
                                loc: None,
                            }),
                            _ => unreachable!(),
                        }
                    }
                    BinOp::Multiply => {
                        // handle what's represented as u32s in the compiler
                        match done_on {
                            DataType::U8 => Some(Expr::Primitive {
                                val: Value::gen_u8((*lhs_int as u8).wrapping_mul(*rhs_int as u8)),
                                loc: None,
                            }),
                            DataType::I8 => Some(Expr::Primitive {
                                val: Value::gen_i8((*lhs_int as i8).wrapping_mul(*rhs_int as i8)),
                                loc: None,
                            }),
                            DataType::U16 => Some(Expr::Primitive {
                                val: Value::gen_u16(
                                    (*lhs_int as u16).wrapping_mul(*rhs_int as u16),
                                ),
                                loc: None,
                            }),
                            DataType::I16 => Some(Expr::Primitive {
                                val: Value::gen_i16(
                                    (*lhs_int as i16).wrapping_mul(*rhs_int as i16),
                                ),
                                loc: None,
                            }),
                            DataType::U32 => Some(Expr::Primitive {
                                val: Value::gen_u32(lhs_int.wrapping_mul(*rhs_int)),
                                loc: None,
                            }),
                            _ => unreachable!(),
                        }
                    }
                    BinOp::Divide => {
                        if *rhs_int == 0 {
                            err.div_by_zero(self.curr_loc.clone());
                            return Some(zero(done_on, None));
                        }
                        // handle what's represented as u32s in the compiler
                        match done_on {
                            DataType::U8 => Some(Expr::Primitive {
                                val: Value::gen_u8((*lhs_int as u8).wrapping_div(*rhs_int as u8)),
                                loc: None,
                            }),
                            DataType::I8 => Some(Expr::Primitive {
                                val: Value::gen_i8((*lhs_int as i8).wrapping_div(*rhs_int as i8)),
                                loc: None,
                            }),
                            DataType::U16 => Some(Expr::Primitive {
                                val: Value::gen_u16(
                                    (*lhs_int as u16).wrapping_div(*rhs_int as u16),
                                ),
                                loc: None,
                            }),
                            DataType::I16 => Some(Expr::Primitive {
                                val: Value::gen_i16(
                                    (*lhs_int as i16).wrapping_div(*rhs_int as i16),
                                ),
                                loc: None,
                            }),
                            DataType::U32 => Some(Expr::Primitive {
                                val: Value::gen_u32(lhs_int.wrapping_div(*rhs_int)),
                                loc: None,
                            }),
                            _ => unreachable!(),
                        }
                    }
                    BinOp::Modulo => {
                        if *rhs_int == 0 {
                            err.div_by_zero(self.curr_loc.clone());
                            return Some(zero(done_on, None));
                        }
                        // handle what's represented as u32s in the compiler
                        match done_on {
                            DataType::U8 => Some(Expr::Primitive {
                                val: Value::gen_u8(*lhs_int as u8 % *rhs_int as u8),
                                loc: None,
                            }),
                            DataType::I8 => Some(Expr::Primitive {
                                val: Value::gen_i8(*lhs_int as i8 % *rhs_int as i8),
                                loc: None,
                            }),
                            DataType::U16 => Some(Expr::Primitive {
                                val: Value::gen_u16(*lhs_int as u16 % *rhs_int as u16),
                                loc: None,
                            }),
                            DataType::I16 => Some(Expr::Primitive {
                                val: Value::gen_i16(*lhs_int as i16 % *rhs_int as i16),
                                loc: None,
                            }),
                            DataType::U32 => Some(Expr::Primitive {
                                val: Value::gen_u32(lhs_int % rhs_int),
                                loc: None,
                            }),
                            _ => unreachable!(),
                        }
                    }
                    BinOp::LShift => Some(Expr::Primitive {
                        val: Value::gen_u32(lhs_int << rhs_int),
                        loc: None,
                    }),
                    BinOp::RShift => Some(Expr::Primitive {
                        val: Value::gen_u32(lhs_int >> rhs_int),
                        loc: None,
                    }),
                    BinOp::BitAnd => Some(Expr::Primitive {
                        val: Value::gen_u32(lhs_int & rhs_int),
                        loc: None,
                    }),
                    BinOp::BitOr => Some(Expr::Primitive {
                        val: Value::gen_u32(lhs_int | rhs_int),
                        loc: None,
                    }),
                    BinOp::BitXor => Some(Expr::Primitive {
                        val: Value::gen_u32(lhs_int ^ rhs_int),
                        loc: None,
                    }),
                    _ => None,
                };
            }
        }
        None
    }

    fn fold_i64s_binop(
        &mut self,
        lhs_val: &Option<i64>,
        rhs_val: &Option<i64>,
        op: &BinOp,
        err: &mut ErrorGen,
    ) -> Option<Expr> {
        if let Some(lhs_int) = lhs_val {
            if let Some(rhs_int) = rhs_val {
                return match op {
                    BinOp::EQ => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int == rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::NE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int != rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::GE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int >= rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::GT => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int > rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::LE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int <= rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::LT => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int < rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::Add => Some(Expr::Primitive {
                        val: Value::gen_u64(lhs_int.wrapping_add(*rhs_int) as u64),
                        loc: None,
                    }),
                    BinOp::Subtract => Some(Expr::Primitive {
                        val: Value::gen_u64(lhs_int.wrapping_sub(*rhs_int) as u64),
                        loc: None,
                    }),
                    BinOp::Multiply => Some(Expr::Primitive {
                        val: Value::gen_u64(lhs_int.wrapping_mul(*rhs_int) as u64),
                        loc: None,
                    }),
                    BinOp::Divide => {
                        if *rhs_int == 0 {
                            err.div_by_zero(self.curr_loc.clone());
                            return Some(zero(&DataType::U64, None));
                        }
                        Some(Expr::Primitive {
                            val: Value::gen_u64(lhs_int.wrapping_div(*rhs_int) as u64),
                            loc: None,
                        })
                    }
                    BinOp::Modulo => {
                        if *rhs_int == 0 {
                            err.div_by_zero(self.curr_loc.clone());
                            return Some(zero(&DataType::U64, None));
                        }
                        Some(Expr::Primitive {
                            val: Value::gen_u64((lhs_int % rhs_int) as u64),
                            loc: None,
                        })
                    }
                    BinOp::LShift => Some(Expr::Primitive {
                        val: Value::gen_u64((lhs_int << rhs_int) as u64),
                        loc: None,
                    }),
                    BinOp::RShift => Some(Expr::Primitive {
                        val: Value::gen_u64((lhs_int >> rhs_int) as u64),
                        loc: None,
                    }),
                    BinOp::BitAnd => Some(Expr::Primitive {
                        val: Value::gen_u64((lhs_int & rhs_int) as u64),
                        loc: None,
                    }),
                    BinOp::BitOr => Some(Expr::Primitive {
                        val: Value::gen_u64((lhs_int | rhs_int) as u64),
                        loc: None,
                    }),
                    BinOp::BitXor => Some(Expr::Primitive {
                        val: Value::gen_u64((lhs_int ^ rhs_int) as u64),
                        loc: None,
                    }),
                    _ => None,
                };
            }
        }
        None
    }
    fn fold_u64s_binop(
        &mut self,
        lhs_val: &Option<u64>,
        rhs_val: &Option<u64>,
        op: &BinOp,
        err: &mut ErrorGen,
    ) -> Option<Expr> {
        if let Some(lhs_int) = lhs_val {
            if let Some(rhs_int) = rhs_val {
                return match op {
                    BinOp::EQ => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int == rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::NE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int != rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::GE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int >= rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::GT => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int > rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::LE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int <= rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::LT => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int < rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::Add => Some(Expr::Primitive {
                        val: Value::gen_u64(lhs_int.wrapping_add(*rhs_int)),
                        loc: None,
                    }),
                    BinOp::Subtract => Some(Expr::Primitive {
                        val: Value::gen_u64(lhs_int.wrapping_sub(*rhs_int)),
                        loc: None,
                    }),
                    BinOp::Multiply => Some(Expr::Primitive {
                        val: Value::gen_u64(lhs_int.wrapping_mul(*rhs_int)),
                        loc: None,
                    }),
                    BinOp::Divide => {
                        if *rhs_int == 0 {
                            err.div_by_zero(self.curr_loc.clone());
                            return Some(zero(&DataType::U64, None));
                        }
                        Some(Expr::Primitive {
                            val: Value::gen_u64(lhs_int.wrapping_div(*rhs_int)),
                            loc: None,
                        })
                    }
                    BinOp::Modulo => {
                        if *rhs_int == 0 {
                            err.div_by_zero(self.curr_loc.clone());
                            return Some(zero(&DataType::U64, None));
                        }
                        Some(Expr::Primitive {
                            val: Value::gen_u64(lhs_int % rhs_int),
                            loc: None,
                        })
                    }
                    BinOp::LShift => Some(Expr::Primitive {
                        val: Value::gen_u64(lhs_int << rhs_int),
                        loc: None,
                    }),
                    BinOp::RShift => Some(Expr::Primitive {
                        val: Value::gen_u64(lhs_int >> rhs_int),
                        loc: None,
                    }),
                    BinOp::BitAnd => Some(Expr::Primitive {
                        val: Value::gen_u64(lhs_int & rhs_int),
                        loc: None,
                    }),
                    BinOp::BitOr => Some(Expr::Primitive {
                        val: Value::gen_u64(lhs_int | rhs_int),
                        loc: None,
                    }),
                    BinOp::BitXor => Some(Expr::Primitive {
                        val: Value::gen_u64(lhs_int ^ rhs_int),
                        loc: None,
                    }),
                    _ => None,
                };
            }
        }
        None
    }

    fn fold_f32s_binop(
        &mut self,
        lhs_val: &Option<f32>,
        rhs_val: &Option<f32>,
        op: &BinOp,
        err: &mut ErrorGen,
    ) -> Option<Expr> {
        if let Some(lhs_int) = lhs_val {
            if let Some(rhs_int) = rhs_val {
                return match op {
                    BinOp::EQ => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int == rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::NE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int != rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::GE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int >= rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::GT => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int > rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::LE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int <= rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::LT => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int < rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::Add => Some(Expr::Primitive {
                        val: Value::gen_f32(lhs_int.add(*rhs_int)),
                        loc: None,
                    }),
                    BinOp::Subtract => Some(Expr::Primitive {
                        val: Value::gen_f32(lhs_int.sub(*rhs_int)),
                        loc: None,
                    }),
                    BinOp::Multiply => Some(Expr::Primitive {
                        val: Value::gen_f32(lhs_int.mul(*rhs_int)),
                        loc: None,
                    }),
                    BinOp::Divide => {
                        if rhs_int.eq(&0f32) {
                            err.div_by_zero(self.curr_loc.clone())
                        }
                        Some(Expr::Primitive {
                            val: Value::gen_f32(lhs_int.div(*rhs_int)),
                            loc: None,
                        })
                    }
                    BinOp::Modulo => {
                        if rhs_int.eq(&0f32) {
                            err.div_by_zero(self.curr_loc.clone())
                        }
                        Some(Expr::Primitive {
                            val: Value::gen_f32(lhs_int.rem(rhs_int)),
                            loc: None,
                        })
                    }
                    BinOp::LShift
                    | BinOp::RShift
                    | BinOp::BitAnd
                    | BinOp::BitOr
                    | BinOp::BitXor => unreachable!(),
                    _ => None,
                };
            }
        }
        None
    }

    fn fold_f64s_binop(
        &mut self,
        lhs_val: &Option<f64>,
        rhs_val: &Option<f64>,
        op: &BinOp,
        err: &mut ErrorGen,
    ) -> Option<Expr> {
        if let Some(lhs_int) = lhs_val {
            if let Some(rhs_int) = rhs_val {
                return match op {
                    BinOp::EQ => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int == rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::NE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int != rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::GE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int >= rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::GT => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int > rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::LE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int <= rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::LT => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_int < rhs_int,
                        },
                        loc: None,
                    }),
                    BinOp::Add => Some(Expr::Primitive {
                        val: Value::gen_f64(lhs_int.add(*rhs_int)),
                        loc: None,
                    }),
                    BinOp::Subtract => Some(Expr::Primitive {
                        val: Value::gen_f64(lhs_int.sub(*rhs_int)),
                        loc: None,
                    }),
                    BinOp::Multiply => Some(Expr::Primitive {
                        val: Value::gen_f64(lhs_int.mul(*rhs_int)),
                        loc: None,
                    }),
                    BinOp::Divide => {
                        if rhs_int.eq(&0f64) {
                            err.div_by_zero(self.curr_loc.clone())
                        }
                        Some(Expr::Primitive {
                            val: Value::gen_f64(lhs_int.div(*rhs_int)),
                            loc: None,
                        })
                    }
                    BinOp::Modulo => {
                        if rhs_int.eq(&0f64) {
                            err.div_by_zero(self.curr_loc.clone())
                        }
                        Some(Expr::Primitive {
                            val: Value::gen_f64(lhs_int.rem(rhs_int)),
                            loc: None,
                        })
                    }
                    BinOp::LShift
                    | BinOp::RShift
                    | BinOp::BitAnd
                    | BinOp::BitOr
                    | BinOp::BitXor => unreachable!(),
                    _ => None,
                };
            }
        }
        None
    }

    fn fold_numeric_unop(
        &mut self,
        expr: &Expr,
        op: &UnOp,
        _done_on: &DataType,
        err: &mut ErrorGen,
    ) -> Option<Expr> {
        let val = self.get_i32(expr);
        if let Some(res) = self.fold_i32_unop(&val, op, err) {
            return Some(res);
        }
        let val = Self::get_u32(expr);
        if let Some(res) = self.fold_u32_unop(&val, op, err) {
            return Some(res);
        }
        let val = self.get_i64(expr);
        if let Some(res) = self.fold_i64_unop(&val, op, err) {
            return Some(res);
        }
        let val = self.get_u64(expr);
        if let Some(res) = self.fold_u64_unop(&val, op, err) {
            return Some(res);
        }
        let val = self.get_f32(expr);
        if let Some(res) = self.fold_f32_unop(&val, op, err) {
            return Some(res);
        }
        let val = self.get_f64(expr);
        if let Some(res) = self.fold_f64_unop(&val, op, err) {
            return Some(res);
        }
        None
    }

    fn fold_i32_unop(&mut self, val: &Option<i32>, op: &UnOp, _err: &mut ErrorGen) -> Option<Expr> {
        if let Some(val) = val {
            return match op {
                UnOp::BitwiseNot => Some(Expr::Primitive {
                    val: Value::gen_i32(!val),
                    loc: None,
                }),
                _ => None,
            };
        }
        None
    }

    fn fold_u32_unop(&mut self, val: &Option<u32>, op: &UnOp, _err: &mut ErrorGen) -> Option<Expr> {
        if let Some(val) = val {
            return match op {
                UnOp::BitwiseNot => Some(Expr::Primitive {
                    val: Value::gen_u32(!val),
                    loc: None,
                }),
                _ => None,
            };
        }
        None
    }

    fn fold_i64_unop(&mut self, val: &Option<i64>, op: &UnOp, _err: &mut ErrorGen) -> Option<Expr> {
        if let Some(val) = val {
            return match op {
                UnOp::BitwiseNot => Some(Expr::Primitive {
                    val: Value::gen_i64(!val),
                    loc: None,
                }),
                _ => None,
            };
        }
        None
    }

    fn fold_u64_unop(&mut self, val: &Option<u64>, op: &UnOp, _err: &mut ErrorGen) -> Option<Expr> {
        if let Some(val) = val {
            return match op {
                UnOp::BitwiseNot => Some(Expr::Primitive {
                    val: Value::gen_u64(!val),
                    loc: None,
                }),
                _ => None,
            };
        }
        None
    }

    fn fold_f32_unop(&mut self, val: &Option<f32>, op: &UnOp, _err: &mut ErrorGen) -> Option<Expr> {
        if let Some(_val) = val {
            return match op {
                UnOp::BitwiseNot => unreachable!(),
                _ => None,
            };
        }
        None
    }

    fn fold_f64_unop(&mut self, val: &Option<f64>, op: &UnOp, _err: &mut ErrorGen) -> Option<Expr> {
        if let Some(_val) = val {
            return match op {
                UnOp::BitwiseNot => unreachable!(),
                _ => None,
            };
        }
        None
    }

    fn fold_strings(
        &mut self,
        lhs_val: &Option<String>,
        rhs_val: &Option<String>,
        op: &BinOp,
    ) -> Option<Expr> {
        if let Some(lhs_str) = lhs_val {
            if let Some(rhs_str) = rhs_val {
                return match op {
                    BinOp::EQ => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_str == rhs_str,
                        },
                        loc: None,
                    }),
                    BinOp::NE => Some(Expr::Primitive {
                        val: Value::Boolean {
                            val: lhs_str != rhs_str,
                        },
                        loc: None,
                    }),
                    _ => None,
                };
            }
        }
        None
    }

    fn fold_ternary(&mut self, ternary: &Expr, table: &SymbolTable, err: &mut ErrorGen) -> Expr {
        self.curr_loc = ternary.loc().clone();
        match ternary {
            Expr::Ternary {
                cond,
                conseq,
                alt,
                ty,
                ..
            } => {
                let cond = self.fold_expr_inner(cond, table, err);
                let conseq = self.fold_expr_inner(conseq, table, err);
                let alt = self.fold_expr_inner(alt, table, err);

                // check if the condition folds to true/false!
                let cond_val = self.get_single_bool_inner(&cond);
                return if let Some(cond_bool) = cond_val {
                    // the condition folds to a primitive bool!
                    if cond_bool {
                        // it's a true, evaluates to the conseq
                        conseq
                    } else {
                        // it's a false, evaluates to the alt
                        alt
                    }
                } else {
                    // condition doesn't fold to a primitive, return folded variation.
                    Expr::Ternary {
                        cond: Box::new(cond),
                        conseq: Box::new(conseq),
                        alt: Box::new(alt),
                        ty: ty.clone(),
                        loc: None,
                    }
                };
            }
            _ => {
                // ignore
            }
        }
        ternary.clone()
    }

    fn fold_call(&mut self, call: &Expr, table: &SymbolTable, err: &mut ErrorGen) -> Expr {
        self.curr_loc = call.loc().clone();
        let Expr::Call {
            fn_target,
            args,
            kind,
            loc,
        } = call
        else {
            return call.clone();
        };

        // Dispatch on the verifier-resolved CallKind. Each kind has its own
        // fold path; we never fall through between them.
        match kind {
            CallKind::Lib {
                rec_id,
                lib_name,
                annotation: Some(ann),
            } if ann.is_static() && !self.as_monitor_module => {
                // Bytecode-rewriting target: statically evaluate the call.
                self.fold_static_lib_call(lib_name, *rec_id, fn_target, args, loc, table, err)
            }
            CallKind::Lib { .. } => {
                // Non-static lib call (or @static under the monitor-module
                // target). Just fold the args and rebuild — emitter handles
                // the actual call site.
                let folded_args = args
                    .iter()
                    .map(|a| self.fold_expr_inner(a, table, err))
                    .collect();
                Expr::Call {
                    fn_target: fn_target.clone(),
                    args: folded_args,
                    kind: kind.clone(),
                    loc: loc.clone(),
                }
            }
            CallKind::TypeUtil {
                receiver_var,
                receiver_ty,
                ..
            } => {
                if let Some(folded) = self.fold_type_utils_call(
                    receiver_var,
                    receiver_ty,
                    fn_target,
                    args,
                    loc,
                    table,
                    err,
                ) {
                    return folded;
                }
                // Couldn't fold (receiver isn't a constant): rebuild with
                // folded args, leave the call shape intact for the emitter.
                let folded_args = args
                    .iter()
                    .map(|a| self.fold_expr_inner(a, table, err))
                    .collect();
                Expr::Call {
                    fn_target: fn_target.clone(),
                    args: folded_args,
                    kind: kind.clone(),
                    loc: loc.clone(),
                }
            }
            CallKind::Global { rec_id, .. } => {
                let fn_name = match &**fn_target {
                    Expr::VarId { name, .. } => name.clone(),
                    _ => return call.clone(),
                };
                let Some(Record::Fn { def, .. }) = table.get_record(*rec_id) else {
                    return self.unchanged_call(fn_target, args, loc, table, err);
                };
                if matches!(def, Definition::CompilerStatic) {
                    return self.handle_special_fn_call(call, &fn_name, args, table, err);
                }
                // Plain global call — fold args and rebuild.
                let folded_args = args
                    .iter()
                    .map(|a| self.fold_expr_inner(a, table, err))
                    .collect();
                Expr::Call {
                    fn_target: fn_target.clone(),
                    args: folded_args,
                    kind: kind.clone(),
                    loc: loc.clone(),
                }
            }
            CallKind::Pending { .. } => {
                // Synthesized post-typecheck (and not resolved). Fold args
                // and rebuild — emitter will report the unresolved call.
                self.unchanged_call(fn_target, args, loc, table, err)
            }
        }
    }

    fn handle_special_fn_call(
        &mut self,
        call: &Expr,
        target_fn_name: &str,
        args: &[Expr],
        table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Expr {
        let mut folded_args = vec![];
        for arg in args.iter() {
            folded_args.push(ExprFolder::fold_expr(
                arg,
                self.registry,
                self.as_monitor_module,
                table,
                self.emitted_strings,
                self.app_wasm,
                err,
            ));
        }

        // Migrated builtins lower through their `Fold` impl; the rest still
        // dispatch by name below.
        if let Some(foldable) = lookup_fold(target_fn_name) {
            return foldable.fold(self, call, &folded_args, table, err);
        }

        match target_fn_name {
            "addr" => self.handle_addr(call, &folded_args, table, err),
            "len" => self.handle_len(call, &folded_args, table, err),
            _ => {
                let Expr::Call {
                    fn_target,
                    kind,
                    loc,
                    ..
                } = call
                else {
                    unreachable!();
                };
                Expr::Call {
                    fn_target: fn_target.clone(),
                    args: folded_args,
                    kind: kind.clone(),
                    loc: loc.clone(),
                }
            }
        }
    }

    fn handle_addr(
        &mut self,
        orig_call: &Expr,
        args: &[Expr],
        table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Expr {
        // Assume the correct args since we've gone through typechecking at this point!
        let arg0 = self.fold_expr_inner(&args[0], table, err);
        let s = match arg0 {
            Expr::Primitive {
                val: Value::Str { val, .. },
                ..
            } => val.clone(),
            _ => return orig_call.clone(),
        };
        let addr = self.emitted_strings.get(&s).unwrap().mem_offset;

        Expr::Primitive {
            val: Value::gen_u32(addr as u32),
            loc: None,
        }
    }

    fn handle_len(
        &mut self,
        orig_call: &Expr,
        args: &[Expr],
        table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Expr {
        // Assume the correct args since we've gone through typechecking at this point!
        let arg0 = self.fold_expr_inner(&args[0], table, err);
        let s = match arg0 {
            Expr::Primitive {
                val: Value::Str { val, .. },
                ..
            } => val.clone(),
            _ => return orig_call.clone(),
        };

        Expr::Primitive {
            val: Value::gen_u32(s.len() as u32),
            loc: None,
        }
    }

    fn fold_var_id(&mut self, var_id: &Expr, table: &SymbolTable) -> Expr {
        self.curr_loc = var_id.loc().clone();
        if let Expr::VarId { name, .. } = &var_id {
            let Some(Var { value, .. }) = table.lookup_var(name, false) else {
                return var_id.clone(); // ignore
            };
            if value.is_some() {
                return Expr::Primitive {
                    val: value.as_ref().unwrap().clone(),
                    loc: None,
                };
            }
        }
        var_id.clone()
    }
    fn fold_primitive(
        &mut self,
        primitive: &Expr,
        table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Expr {
        self.curr_loc = primitive.loc().clone();
        match primitive {
            Expr::Primitive {
                val: Value::Tuple { vals, ty },
                loc,
            } => {
                let mut folded_vals = vec![];

                for val in vals.iter() {
                    folded_vals.push(self.fold_expr_inner(val, table, err))
                }

                Expr::Primitive {
                    val: Value::Tuple {
                        vals: folded_vals,
                        ty: ty.clone(),
                    },
                    loc: loc.clone(),
                }
            }
            _ => primitive.clone(),
        }
    }
    fn get_single_bool_inner(&mut self, expr: &Expr) -> Option<bool> {
        self.curr_loc = expr.loc().clone();
        match expr {
            Expr::Primitive {
                val: Value::Boolean { val, .. },
                ..
            } => Some(*val),
            _ => None,
        }
    }
    fn get_bool(&mut self, lhs: &Expr, rhs: &Expr) -> (Option<bool>, Option<bool>) {
        self.curr_loc = lhs.loc().clone();
        let lhs_val = self.get_single_bool_inner(lhs);
        self.curr_loc = rhs.loc().clone();
        let rhs_val = self.get_single_bool_inner(rhs);
        (lhs_val, rhs_val)
    }
    fn get_i32s(&mut self, lhs: &Expr, rhs: &Expr) -> (Option<i32>, Option<i32>) {
        (self.get_i32(lhs), self.get_i32(rhs))
    }
    fn get_i32(&mut self, expr: &Expr) -> Option<i32> {
        match expr {
            Expr::Primitive {
                val:
                    Value::Number {
                        val: NumLit::I32 { val },
                        ..
                    },
                ..
            } => Some(*val),
            _ => None,
        }
    }
    fn get_u32s(&mut self, lhs: &Expr, rhs: &Expr) -> (Option<u32>, Option<u32>) {
        (Self::get_u32(lhs), Self::get_u32(rhs))
    }
    pub(crate) fn get_u32(expr: &Expr) -> Option<u32> {
        match expr {
            Expr::Primitive {
                val:
                    Value::Number {
                        val: NumLit::U32 { val },
                        ..
                    },
                ..
            } => Some(*val),
            _ => None,
        }
    }
    fn get_i64s(&mut self, lhs: &Expr, rhs: &Expr) -> (Option<i64>, Option<i64>) {
        (self.get_i64(lhs), self.get_i64(rhs))
    }
    fn get_i64(&mut self, expr: &Expr) -> Option<i64> {
        match expr {
            Expr::Primitive {
                val:
                    Value::Number {
                        val: NumLit::I64 { val },
                        ..
                    },
                ..
            } => Some(*val),
            _ => None,
        }
    }
    fn get_u64s(&mut self, lhs: &Expr, rhs: &Expr) -> (Option<u64>, Option<u64>) {
        (self.get_u64(lhs), self.get_u64(rhs))
    }
    fn get_u64(&mut self, expr: &Expr) -> Option<u64> {
        match expr {
            Expr::Primitive {
                val:
                    Value::Number {
                        val: NumLit::U64 { val },
                        ..
                    },
                ..
            } => Some(*val),
            _ => None,
        }
    }
    fn get_f32s(&mut self, lhs: &Expr, rhs: &Expr) -> (Option<f32>, Option<f32>) {
        (self.get_f32(lhs), self.get_f32(rhs))
    }
    fn get_f32(&mut self, expr: &Expr) -> Option<f32> {
        match expr {
            Expr::Primitive {
                val:
                    Value::Number {
                        val: NumLit::F32 { val },
                        ..
                    },
                ..
            } => Some(*val),
            _ => None,
        }
    }
    fn get_f64s(&mut self, lhs: &Expr, rhs: &Expr) -> (Option<f64>, Option<f64>) {
        (self.get_f64(lhs), self.get_f64(rhs))
    }
    fn get_f64(&mut self, expr: &Expr) -> Option<f64> {
        match expr {
            Expr::Primitive {
                val:
                    Value::Number {
                        val: NumLit::F64 { val },
                        ..
                    },
                ..
            } => Some(*val),
            _ => None,
        }
    }
    fn get_str(&mut self, lhs: &Expr, rhs: &Expr) -> (Option<String>, Option<String>) {
        self.curr_loc = lhs.loc().clone();
        let lhs_val = match &lhs {
            Expr::Primitive {
                val: Value::Str { val: lhs_val, .. },
                ..
            } => Some(lhs_val.clone()),
            _ => None,
        };
        self.curr_loc = rhs.loc().clone();
        let rhs_val = match &rhs {
            Expr::Primitive {
                val: Value::Str { val: rhs_val, .. },
                ..
            } => Some(rhs_val.clone()),
            _ => None,
        };
        (lhs_val, rhs_val)
    }
}

/// Registry of the foldable intrinsics.
static FOLDERS: &[&dyn Fold] = &[
    &Memid,
    &PageSize,
    &ActiveDataStart,
    &ActiveDataLen,
    &MemSize,
];
fn lookup_fold(name: &str) -> Option<&'static dyn Fold> {
    FOLDERS.iter().copied().find(|f| f.name() == name)
}

trait Fold: Intrinsic {
    fn fold(
        &self,
        folder: &mut ExprFolder,
        call: &Expr,
        args: &[Expr],
        table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Expr;
}

/// Validate that `args[0]` is a constant memory index naming an existing memory.
fn check_mem_id(
    app_wasm: &Module,
    orig_call: &Expr,
    args: &[Expr],
    err: &mut ErrorGen,
) -> Option<u32> {
    let mem_id = ExprFolder::get_u32(&args[0])?;
    if !mem_id_exists(app_wasm, MemoryID(mem_id)) {
        err.add_instr_error_at(&format!("no memory with id {mem_id}"), orig_call.loc());
        return None;
    }
    Some(mem_id)
}

/// Fold a memory builtin to a constant when its memory index is const and
/// resolvable; otherwise leave the call for the emitter.
fn fold_mem_builtin(
    app_wasm: &Module,
    orig_call: &Expr,
    args: &[Expr],
    err: &mut ErrorGen,
    value_of: impl FnOnce(u32) -> u32,
) -> Expr {
    if ExprFolder::get_u32(&args[0]).is_none() {
        return orig_call.clone();
    }
    let val = match check_mem_id(app_wasm, orig_call, args, err) {
        Some(mem_id) => value_of(mem_id),
        None => 0,
    };
    Expr::Primitive {
        val: Value::gen_u32(val),
        loc: orig_call.loc().clone(),
    }
}

impl Fold for Memid {
    fn fold(
        &self,
        folder: &mut ExprFolder,
        _call: &Expr,
        args: &[Expr],
        table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Expr {
        let arg = &args[0];
        let loc = arg.loc().clone();

        // Library handle -> its imported memory.
        if let Expr::VarId { name, .. } = arg {
            if let Some(Record::Library { mem_id, .. }) = table.lookup_lib(name, false) {
                return match mem_id {
                    Some(mem_id) => Expr::Primitive {
                        val: Value::gen_u32(*mem_id),
                        loc: None,
                    },
                    None => {
                        err.add_instr_error_at(
                            &format!("memory has not been imported for library `{name}`"),
                            &loc,
                        );
                        zero(&DataType::U32, None)
                    }
                };
            }
        }

        // bytes / str: instrumentation memory.
        if let Expr::Primitive {
            val: Value::Bytes { mem_id, .. },
            ..
        } = folder.fold_expr_inner(arg, table, err)
        {
            return Expr::Primitive {
                val: Value::gen_u32(mem_id),
                loc,
            };
        }
        if let Some(str_addr) = folder.emitted_strings.values().next() {
            return Expr::Primitive {
                val: Value::gen_u32(str_addr.mem_id),
                loc,
            };
        }
        err.add_instr_error_at(
            "cannot resolve the memory for this value (no bytes were emitted for it)",
            &loc,
        );
        zero(&DataType::U32, None)
    }
}

impl Fold for PageSize {
    fn fold(
        &self,
        folder: &mut ExprFolder,
        call: &Expr,
        args: &[Expr],
        _table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Expr {
        fold_mem_builtin(folder.app_wasm, call, args, err, |mem_id| {
            get_page_size_of(folder.app_wasm, MemoryID(mem_id))
        })
    }
}

impl Fold for ActiveDataStart {
    fn fold(
        &self,
        folder: &mut ExprFolder,
        call: &Expr,
        args: &[Expr],
        _table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Expr {
        fold_mem_builtin(folder.app_wasm, call, args, err, |mem_id| {
            get_active_data_start(folder.app_wasm, MemoryID(mem_id))
        })
    }
}

impl Fold for ActiveDataLen {
    fn fold(
        &self,
        folder: &mut ExprFolder,
        call: &Expr,
        args: &[Expr],
        _table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Expr {
        fold_mem_builtin(folder.app_wasm, call, args, err, |mem_id| {
            get_active_data_len(folder.app_wasm, MemoryID(mem_id))
        })
    }
}

impl Fold for MemSize {
    fn fold(
        &self,
        folder: &mut ExprFolder,
        call: &Expr,
        args: &[Expr],
        _table: &SymbolTable,
        err: &mut ErrorGen,
    ) -> Expr {
        if ExprFolder::get_u32(&args[0]).is_none() {
            err.add_instr_error_at("mem_size expects a constant memory index", args[0].loc());
            return zero(&DataType::U32, call.loc().clone());
        }
        if check_mem_id(folder.app_wasm, call, args, err).is_none() {
            return Expr::Primitive {
                val: Value::gen_u32(0),
                loc: call.loc().clone(),
            };
        }
        let Expr::Call {
            fn_target,
            kind,
            loc,
            ..
        } = call
        else {
            unreachable!();
        };
        Expr::Call {
            fn_target: fn_target.clone(),
            args: args.to_vec(),
            kind: kind.clone(),
            loc: loc.clone(),
        }
    }
}

/// Registry of the foldable type methods.
static METHOD_FOLDERS: &[&dyn FoldMethod] = &[
    &StrLen,
    &StrAddr,
    &StrContains,
    &StrStartsWith,
    &StrEndsWith,
    &BytesAddr,
    &BytesLen,
];
fn lookup_method_fold(
    receiver_ty: &DataType,
    name: &str,
) -> Option<&'static dyn FoldMethod> {
    METHOD_FOLDERS.iter().copied().find(|f| {
        f.name() == name
            && matches!(f.namespace(), Namespace::Method(ReceiverClass::Exact(t)) if &t == receiver_ty)
    })
}

trait FoldMethod: Intrinsic {
    fn fold(
        &self,
        folder: &mut ExprFolder,
        receiver: &Value,
        args: &[Value],
        loc: &Option<Location>,
        err: &mut ErrorGen,
    ) -> Expr;
}

impl FoldMethod for StrLen {
    fn fold(
        &self,
        _folder: &mut ExprFolder,
        receiver: &Value,
        _args: &[Value],
        loc: &Option<Location>,
        _err: &mut ErrorGen,
    ) -> Expr {
        Expr::Primitive {
            val: Value::gen_u32(StringUtils::len(receiver)),
            loc: loc.clone(),
        }
    }
}

impl FoldMethod for StrAddr {
    fn fold(
        &self,
        folder: &mut ExprFolder,
        receiver: &Value,
        _args: &[Value],
        loc: &Option<Location>,
        err: &mut ErrorGen,
    ) -> Expr {
        let res = match StringUtils::addr(receiver, folder.emitted_strings) {
            Some(res) => res,
            None => {
                err.add_internal_error(
                    "could not resolve the address of a string that was not emitted into memory",
                    loc,
                );
                0
            }
        };
        Expr::Primitive {
            val: Value::gen_u32(res),
            loc: loc.clone(),
        }
    }
}

impl FoldMethod for StrContains {
    fn fold(
        &self,
        _folder: &mut ExprFolder,
        receiver: &Value,
        args: &[Value],
        loc: &Option<Location>,
        _err: &mut ErrorGen,
    ) -> Expr {
        Expr::Primitive {
            val: Value::gen_bool(StringUtils::contains(receiver, args)),
            loc: loc.clone(),
        }
    }
}

impl FoldMethod for StrStartsWith {
    fn fold(
        &self,
        _folder: &mut ExprFolder,
        receiver: &Value,
        args: &[Value],
        loc: &Option<Location>,
        _err: &mut ErrorGen,
    ) -> Expr {
        Expr::Primitive {
            val: Value::gen_bool(StringUtils::starts_with(receiver, args)),
            loc: loc.clone(),
        }
    }
}

impl FoldMethod for StrEndsWith {
    fn fold(
        &self,
        _folder: &mut ExprFolder,
        receiver: &Value,
        args: &[Value],
        loc: &Option<Location>,
        _err: &mut ErrorGen,
    ) -> Expr {
        Expr::Primitive {
            val: Value::gen_bool(StringUtils::ends_with(receiver, args)),
            loc: loc.clone(),
        }
    }
}

impl FoldMethod for BytesAddr {
    fn fold(
        &self,
        _folder: &mut ExprFolder,
        receiver: &Value,
        _args: &[Value],
        loc: &Option<Location>,
        err: &mut ErrorGen,
    ) -> Expr {
        Expr::Primitive {
            val: Value::gen_u32(bytes_field(receiver, loc, err, |addr, _len| addr)),
            loc: loc.clone(),
        }
    }
}

impl FoldMethod for BytesLen {
    fn fold(
        &self,
        _folder: &mut ExprFolder,
        receiver: &Value,
        _args: &[Value],
        loc: &Option<Location>,
        err: &mut ErrorGen,
    ) -> Expr {
        Expr::Primitive {
            val: Value::gen_u32(bytes_field(receiver, loc, err, |_addr, len| len)),
            loc: loc.clone(),
        }
    }
}

fn bytes_field(
    val: &Value,
    loc: &Option<Location>,
    err: &mut ErrorGen,
    select: impl FnOnce(u32, u32) -> u32,
) -> u32 {
    let Value::Bytes { addr, len, .. } = val else {
        err.add_internal_error(
            &format!("expected a bytes value for a bytes utility call, got: {val:?}"),
            loc,
        );
        return 0;
    };
    select(*addr, *len)
}
