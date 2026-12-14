use crate::common::error::ErrorGen;
use crate::common::rule_tracker::RuleTracker;
use crate::generator::ast::StackReq;
use crate::parser::generic_constraint::GenericConstraint;
use crate::parser::intrinsics::{self, ParamTy};
use crate::parser::provider_handler::{Event, Package, Probe, Provider};
use crate::parser::types::Definition::{CompilerDynamic, CompilerStatic};
use crate::parser::types::{
    Annotation, BinOp, Block, CallKind, DataType, Definition, Expr, Fn, Group, Location, NumLit,
    Script, Statement, UnOp, Value, Whamm, WhammVisitorMut,
};
use crate::verifier::builder_visitor::SymbolTableBuilder;
use crate::verifier::types::{FoldClass, Record, SymbolTable, ValueLiveness};
use crate::verifier::visitor::VerifierVisitorTyped;
use pest::error::LineColLocation;
use std::collections::{HashMap, HashSet};
use std::vec;
use wirm::Module;

const UNEXPECTED_ERR_MSG: &str =
    "TypeChecker: Looks like you've found a bug...please report this behavior! Exiting now...";

pub fn type_check(ast: &mut Whamm, st: &mut SymbolTable, err: &mut ErrorGen) -> (bool, bool) {
    let mut type_checker = TypeChecker::new(st, err);
    type_checker.visit_whamm(ast);
    let has_reports = type_checker.has_reports;

    // note that parser errors might propagate here
    (!err.has_errors, has_reports)
}

pub fn build_symbol_table(
    ast: &mut Whamm,
    user_libs: &HashMap<String, (Option<String>, Module)>,
    err: &mut ErrorGen,
) -> SymbolTable {
    let mut visitor = SymbolTableBuilder {
        table: SymbolTable::new(),
        user_libs,
        err,
        curr_whamm: None,
        curr_script: None,
        curr_provider: None,
        curr_package: None,
        curr_event: None,
        curr_mode: None,
        curr_probe: None,
        curr_fn: None,
        aliases: HashMap::default(),
        used_derived_vars: HashSet::default(),
        derived_vars: HashMap::default(),
        req_args: StackReq::None,
    };
    visitor.visit_whamm(ast);
    visitor.table
}
pub fn check_duplicate_id(
    name: &str,
    loc: &Option<Location>,
    definition: &Definition,
    table: &SymbolTable,
    err: &mut ErrorGen,
) -> bool {
    check_duplicate_id_impl(name, loc, definition, table, err, false)
}

pub fn check_duplicate_id_in_curr_scope(
    name: &str,
    loc: &Option<Location>,
    definition: &Definition,
    table: &SymbolTable,
    err: &mut ErrorGen,
) -> bool {
    check_duplicate_id_impl(name, loc, definition, table, err, true)
}

fn check_duplicate_id_impl(
    name: &str,
    loc: &Option<Location>,
    definition: &Definition,
    table: &SymbolTable,
    err: &mut ErrorGen,
    curr_scope_only: bool,
) -> bool {
    let existing = if curr_scope_only {
        table.lookup_in_curr_scope(name)
    } else {
        table.lookup(name)
    };
    if let Some(rec_id) = existing {
        let Some(old_rec) = table.get_record(rec_id) else {
            unreachable!("Could not find record with id: {rec_id}");
        };
        let old_loc = old_rec.loc();
        if old_loc.is_none() {
            //make sure old_rec is comp defined
            if old_rec.is_comp_defined() {
                let new_loc = loc.as_ref().map(|l| l.line_col.clone());
                err.compiler_fn_overload_error(name.to_string(), new_loc);
            } else {
                panic!("{UNEXPECTED_ERR_MSG} Expected other record to be defined by compiler.");
            }
        } else if loc.is_none() {
            // happens if new ID is compiler-defined or is a user-def func without location
            //if new ID is compiler-defined, throw compiler overload error for the old record
            if definition.is_comp_defined() {
                err.compiler_fn_overload_error(
                    name.to_string(),
                    old_loc.clone().map(|l| l.line_col),
                );
            } else {
                //otherwise throw unexpected error as user-def fn has no loc
                unreachable!("{UNEXPECTED_ERR_MSG} Expected record to be compiler defined.");
            }
        } else {
            err.duplicate_identifier_error(
                name.to_string(),
                loc.clone().map(|l| l.line_col),
                old_loc.clone().map(|l| l.line_col),
            );
        }
        return true;
    }
    false
}

#[derive(Clone, Debug, Default)]
pub enum InferTy {
    Known(DataType),
    #[default]
    Error,
}
impl InferTy {
    pub fn known(self) -> Option<DataType> {
        match self {
            InferTy::Known(ty) => Some(ty),
            InferTy::Error => None,
        }
    }
}
impl From<DataType> for InferTy {
    fn from(ty: DataType) -> Self {
        InferTy::Known(ty)
    }
}
impl From<Option<DataType>> for InferTy {
    fn from(ty: Option<DataType>) -> Self {
        match ty {
            Some(ty) => InferTy::Known(ty),
            None => InferTy::Error,
        }
    }
}

/// The type parameter name if `ty` is a `TypeParam`, else `None`.
fn as_typeparam(ty: &DataType) -> Option<&str> {
    match ty {
        DataType::TypeParam(name) => Some(name.as_str()),
        _ => None,
    }
}

/// Classification of an operand that shares an operation with a type parameter.
enum LiteralClass {
    /// An integer literal (deferred `NumericLiteral`, or a resolved integer `Number`).
    /// It can ride a type parameter: the per-site monomorphizer resolves/casts it to the
    /// var's concrete type.
    Integer,
    /// A float literal — cannot be monomorphized to an arbitrary numeric type per site.
    Float,
    /// Not a numeric literal at all (e.g. a concrete-typed operand).
    NotLiteral,
}
impl LiteralClass {
    /// Classify an operand expression for the purpose of combining it with a type parameter.
    fn classify(expr: &Expr) -> Self {
        let Expr::Primitive { val, .. } = expr else {
            return LiteralClass::NotLiteral;
        };
        match val {
            // `NumericLiteral` is the deferred integer form (raw: i128).
            Value::NumericLiteral { .. } => LiteralClass::Integer,
            Value::Number { val: num, .. } => match num {
                NumLit::F32 { .. } | NumLit::F64 { .. } => LiteralClass::Float,
                _ => LiteralClass::Integer,
            },
            _ => LiteralClass::NotLiteral,
        }
    }
}

struct Operand<'e> {
    expr: &'e mut Expr,
    ty: DataType,
    loc: Option<LineColLocation>,
}

struct CalleeSig {
    params: Vec<Option<DataType>>,
    ret_ty: InferTy,
    def: Definition,
    runnable_in_report_decl_init: bool,
    loc: Option<Location>,
}

struct TypeChecker<'a> {
    table: &'a mut SymbolTable,
    err: &'a mut ErrorGen,
    in_script_global: bool,
    in_function: bool,
    in_stmt_expr: bool,
    restrict_probe_local_state: bool,
    has_reports: bool,
    rule_tracker: RuleTracker,

    // shadowing vars already reported for current probe
    reported_bound_var_shadows: HashSet<String>,

    // bookkeeping for casting
    curr_loc: Option<Location>,

    // holds the declared constraint (the contract)
    type_param_constraints: HashMap<String, GenericConstraint>,
    // accumulates the tightest constraint each var actually needs from its usage in the body
    type_param_effective: HashMap<String, GenericConstraint>,
}

impl<'a> TypeChecker<'a> {
    pub fn new(table: &'a mut SymbolTable, err: &'a mut ErrorGen) -> Self {
        Self {
            table,
            err,
            in_script_global: false,
            in_function: false,
            in_stmt_expr: false,
            restrict_probe_local_state: false,
            has_reports: false,
            rule_tracker: RuleTracker::default(),
            reported_bound_var_shadows: HashSet::default(),
            curr_loc: None,
            type_param_constraints: HashMap::default(),
            type_param_effective: HashMap::default(),
        }
    }
    fn error<S: Spanned + ?Sized>(&mut self, msg: impl Into<String>, at: &S) {
        self.err.type_check_error(msg.into(), &at.line_col());
    }
    fn warn<S: Spanned + ?Sized>(&mut self, msg: impl Into<String>, at: &S) {
        self.err.add_typecheck_warn(msg.into(), at.line_col());
    }
    fn add_local(
        &mut self,
        ty: DataType,
        name: String,
        definition: Definition,
        liveness: ValueLiveness,
        loc: &Option<Location>,
    ) {
        if let Some(owner) = self.table.bound_var_owner(&name) {
            if self.reported_bound_var_shadows.insert(name.clone()) {
                self.err.bound_var_collision_error(
                    name.clone(),
                    owner,
                    loc.clone().map(|l| l.line_col),
                );
            }
            // fall through to add the local below (coexists with the bound variable)
        } else {
            if check_duplicate_id_in_curr_scope(&name, loc, &definition, self.table, self.err) {
                return;
            }
        }

        // Add local to scope
        let _ = self.table.put(
            name.clone(),
            Record::Var {
                ty,
                value: None,
                def: definition,
                addr: None,
                fold_class: FoldClass::default(),
                liveness,
                requires: Vec::new(),
                loc: loc.clone(),
            },
        );
    }

    fn reject_probe_local_read_in_persistent_init(&mut self, name: &str, loc: &Option<Location>) {
        let reads_probe_local_value = matches!(
            self.table
                .lookup(name)
                .and_then(|id| self.table.var_liveness(id)),
            Some(ValueLiveness::ProbeLocal)
        );
        if self.restrict_probe_local_state && reads_probe_local_value {
            self.error(
                "Cannot use the probe-local state to initialize this variable with special scoping. Hint: split out the variable's initialization from the declaration.".to_string(),
                loc,
            );
        }
    }

    /// Report bound/user var shadow at use site (once per probe)
    fn check_bound_var_shadow(&mut self, name: &str, loc: &Option<Location>) {
        if self.reported_bound_var_shadows.contains(name) {
            return;
        }
        if let Some(owner) = self.table.detect_bound_var_shadow(name) {
            self.reported_bound_var_shadows.insert(name.to_string());
            self.err.bound_var_collision_error(
                name.to_string(),
                owner,
                loc.clone().map(|l| l.line_col),
            );
        }
    }

    fn lookup_var_type(&mut self, name: &str, loc: &Option<Location>) -> InferTy {
        self.check_bound_var_shadow(name, loc);
        if let Some(id) = self.table.lookup(name) {
            if let Some(Record::Var { ty, .. }) = self.table.get_record(id) {
                return InferTy::Known(ty.clone());
            }
        }
        self.error(format!("`{name}` not found in symbol table"), loc);
        InferTy::Error
    }

    fn ty_storable_in_linear_memory(&self, ty: &DataType) -> bool {
        match ty {
            DataType::TypeParam(name) => self
                .type_param_constraints
                .get(name)
                .map(GenericConstraint::all_leaves_storable)
                .unwrap_or(true),
            other => other.num_bytes().is_some(),
        }
    }

    /// Shared type-checking logic for arithmetic binary ops: Add, Subtract, Multiply, Divide, Modulo.
    ///
    /// `cast_to` is the assignment target type when this expression is the RHS of an assignment,
    /// or `None` when there is no assignment context (e.g. a standalone expression or the RHS is
    /// already wrapped in an explicit cast that handles the coercion).
    fn check_arithmetic_binop(
        &mut self,
        lhs: Operand,
        rhs: Operand,
        cast_to: Option<&DataType>,
    ) -> InferTy {
        let full = span(&lhs.loc, &rhs.loc);
        if !lhs.ty.is_numeric() {
            self.error(
                format!(
                    "Arithmetic operation not allowed on non-numeric type: {}",
                    lhs.ty
                ),
                &full,
            );
            return InferTy::Error;
        }

        if let Some(exp_ty) = cast_to {
            // Guided by assignment target: try to cast operands toward exp_ty.
            if *exp_ty == lhs.ty {
                if lhs.ty == rhs.ty {
                    return InferTy::Known(lhs.ty);
                } else if attempt_implicit_cast(rhs.expr, exp_ty, &rhs.ty, &full, "value", self.err)
                {
                    return InferTy::Known(exp_ty.clone());
                }
            } else if attempt_implicit_cast(lhs.expr, exp_ty, &lhs.ty, &full, "value", self.err) {
                return InferTy::Known(exp_ty.clone());
            }
        } else if lhs.ty == rhs.ty
            || attempt_implicit_cast(rhs.expr, &lhs.ty, &rhs.ty, &rhs.loc, "value", self.err)
        {
            // No assignment context: operands just need to be mutually compatible.
            return InferTy::Known(lhs.ty);
        }
        InferTy::Error
    }

    /// Shared type-checking logic for integer-only binary ops: LShift, RShift, BitAnd, BitOr, BitXor.
    /// `op_name` is used in the error message when a float operand is detected.
    fn check_integer_binop(&mut self, op_name: &str, lhs: Operand, rhs: Operand) -> InferTy {
        let full = span(&lhs.loc, &rhs.loc);
        if matches!(lhs.ty, DataType::F32 | DataType::F64) {
            self.error(
                format!("{op_name} operation not allowed on type: {}", lhs.ty),
                &full,
            );
            return InferTy::Error;
        }

        if lhs.ty.is_numeric()
            && (lhs.ty == rhs.ty
                || attempt_implicit_cast(rhs.expr, &lhs.ty, &rhs.ty, &rhs.loc, "value", self.err))
        {
            return InferTy::Known(lhs.ty);
        }
        if !lhs.ty.is_numeric() {
            self.error(
                format!("{op_name} operation not allowed on type: {}", lhs.ty),
                &full,
            );
        }
        InferTy::Error
    }

    /// Shared type-checking logic for comparison binary ops.
    /// All comparison ops return `Boolean`.
    /// `require_ordered` adds a `lhs_ty.can_implicitly_cast()` guard (used for GT/LT/GE/LE).
    fn check_comparison_binop(
        &mut self,
        lhs: Operand,
        rhs: Operand,
        require_ordered: bool,
    ) -> InferTy {
        let types_compatible = if require_ordered {
            lhs.ty == rhs.ty && lhs.ty.can_implicitly_cast()
        } else {
            lhs.ty == rhs.ty
        };
        if types_compatible
            || attempt_implicit_cast(rhs.expr, &lhs.ty, &rhs.ty, &rhs.loc, "value", self.err)
        {
            InferTy::Known(DataType::Boolean)
        } else {
            InferTy::Error
        }
    }

    /// Type-check a binary operation where at least one operand is a type parameter.
    fn check_typeparam_binop(&mut self, op: &BinOp, lhs: Operand, rhs: Operand) -> InferTy {
        let loc = span(&lhs.loc, &rhs.loc);
        // Logical operators need boolean operands; a numeric type parameter can't be one.
        if matches!(op, BinOp::And | BinOp::Or) {
            self.error(
                "Logical operators require boolean operands, but a type parameter is not boolean"
                    .to_owned(),
                &loc,
            );
            return InferTy::Error;
        }

        let req = GenericConstraint::from_op_requirement(op);

        // Identify the governing type parameter and reconcile the two operands.
        let tp_name = match (as_typeparam(&lhs.ty), as_typeparam(&rhs.ty)) {
            (Some(a), Some(b)) => {
                if a != b {
                    self.error(
                        format!(
                            "Cannot combine distinct type parameters `{a}` and `{b}` in one operation. Hint: reuse the same type parameter if these operands must share a type."
                        ),
                        &loc,
                    );
                    return InferTy::Error;
                }
                a.to_string()
            }
            (Some(a), None) => {
                if !self.reconcile_typeparam_literal(a, rhs.expr, &rhs.ty, &loc) {
                    return InferTy::Error;
                }
                a.to_string()
            }
            (None, Some(b)) => {
                if !self.reconcile_typeparam_literal(b, lhs.expr, &lhs.ty, &loc) {
                    return InferTy::Error;
                }
                b.to_string()
            }
            (None, None) => {
                unreachable!("check_typeparam_binop called without a type parameter operand")
            }
        };

        self.record_type_param_requirement(&tp_name, &req, &loc);

        match op {
            BinOp::EQ | BinOp::NE | BinOp::GT | BinOp::LT | BinOp::GE | BinOp::LE => {
                InferTy::Known(DataType::Boolean)
            }
            _ => InferTy::Known(DataType::TypeParam(tp_name)),
        }
    }

    /// Reconcile a non-type-var operand (`operand`, of type `operand_ty`) that shares an
    /// operation with type parameter `tp`. An integer literal is always accepted (it casts to
    /// any numeric type per site); a float literal is accepted only if every type `tp` admits
    /// is a float (else the integer instantiations couldn't take it); a concrete-typed operand
    /// is a type error. Returns whether the operand is acceptable.
    fn reconcile_typeparam_literal(
        &mut self,
        tp: &str,
        operand: &Expr,
        operand_ty: &DataType,
        loc: &Option<LineColLocation>,
    ) -> bool {
        match LiteralClass::classify(operand) {
            LiteralClass::Integer => true,
            LiteralClass::Float => {
                // A float literal is fine iff `tp` can only be a float type (e.g. `T: float`);
                // then every instantiation casts the literal to its concrete float type. If
                // `tp` could be an integer, the literal can't be monomorphized for those.
                let constraint = self
                    .type_param_constraints
                    .get(tp)
                    .cloned()
                    .unwrap_or(GenericConstraint::Top);
                if constraint
                    .leaves()
                    .iter()
                    .all(|t| matches!(t, DataType::F32 | DataType::F64))
                {
                    return true;
                }
                self.error(
                    format!(
                        "Cannot combine type parameter `{tp}` (which may be an integer type) with a float literal. Hint: declare `{tp}: float`, or use an integer literal."
                    ),
                    loc,
                );
                false
            }
            LiteralClass::NotLiteral => {
                self.error(
                    format!(
                        "Cannot combine type parameter `{tp}` with concrete type `{operand_ty}`. Hint: add an explicit cast to bridge them, e.g. `(<operand> as {tp})`."
                    ),
                    loc,
                );
                false
            }
        }
    }

    /// Record that type parameter `name` was used with an operator requiring `req`.
    /// Enforces the declared constraint as a contract (hard error if a class-declared var
    /// cannot satisfy the operator across its whole declared set) and tightens the var's
    /// effective constraint (`Top`-declared vars are inferred from usage).
    fn record_type_param_requirement<S: Spanned + ?Sized>(
        &mut self,
        name: &str,
        req: &GenericConstraint,
        loc: &S,
    ) {
        let declared = self
            .type_param_constraints
            .get(name)
            .cloned()
            .unwrap_or(GenericConstraint::Top);

        // A class-declared var is a contract: it must satisfy the operator for every
        // type in its declared set. `Top` means "infer", so it is exempt.
        if declared != GenericConstraint::Top && declared.meet(req) != Some(declared.clone()) {
            self.error(
                format!(
                    "Type parameter `{name}` is declared `{declared}`, but this operation requires `{req}`. Hint: declare `{name}: {req}`."
                ),
                loc,
            );
        }

        // Tighten the effective constraint (inference for `Top`; no-op for a satisfied class).
        let current = self
            .type_param_effective
            .get(name)
            .cloned()
            .unwrap_or(GenericConstraint::Top);
        match current.meet(req) {
            Some(m) => {
                self.type_param_effective.insert(name.to_string(), m);
            }
            None => {
                self.error(
                    format!("Conflicting type requirements for type parameter `{name}`."),
                    loc,
                );
            }
        }
    }

    /// Type-check a value literal against an expectation.
    /// When `exp` is `Some(ty)`, tries to implicitly cast the literal to `ty`.
    /// When `None`, returns the literal's native type unchanged.
    fn check_value(&mut self, val: &mut Value, exp: Option<&DataType>) -> InferTy {
        match val {
            Value::NumericLiteral { raw, fmt, token } => {
                // When the expected type is a type parameter, resolve the literal to a default
                // concrete type as if no target were given. The per-site monomorphizer
                // re-casts this literal to each concrete type.
                let cast_to = match exp {
                    Some(DataType::TypeParam(_)) => None,
                    other => other,
                };
                // Resolve the raw integer to a concrete NumLit.
                // Use `cast_to` if present; otherwise default to i32 (fits) or i64 or u64.
                let resolved_ty = if let Some(exp_ty) = cast_to {
                    if let Some((min, max)) = exp_ty.int_bounds() {
                        if *raw < min || *raw > max {
                            let loc = self.curr_loc.as_ref().map(|loc| loc.line_col.clone());
                            self.error(
                                format!("CastError: The value `{raw}` overflows for the type `{exp_ty}`. Please add an explicit cast."),
                                &loc,
                            );
                            return InferTy::Error;
                        }
                    }
                    exp_ty.clone()
                } else if *raw >= i32::MIN as i128 && *raw <= i32::MAX as i128 {
                    DataType::I32
                } else if *raw >= i64::MIN as i128 && *raw <= i64::MAX as i128 {
                    DataType::I64
                } else {
                    DataType::U64
                };
                match Value::num_lit_from_raw(*raw, &resolved_ty) {
                    Some(num_lit) => {
                        *val = Value::Number {
                            val: num_lit,
                            ty: resolved_ty.clone(),
                            token: token.clone(),
                            fmt: fmt.clone(),
                        };
                        InferTy::Known(resolved_ty)
                    }
                    None => {
                        let loc = self.curr_loc.as_ref().map(|loc| loc.line_col.clone());
                        self.error(
                            format!(
                                "TypeError: Cannot resolve numeric literal to type {resolved_ty}"
                            ),
                            &loc,
                        );
                        InferTy::Error
                    }
                }
            }
            Value::Number { .. } | Value::Boolean { .. } => {
                if let Some(exp_ty) = exp {
                    let exp_ty = if let DataType::Tuple { ty_info } = exp_ty {
                        // We're visiting a tuple element; the caller passes the element type directly.
                        // If somehow we still get a Tuple here, guard against it.
                        if let Some(ty) = ty_info.first() {
                            ty
                        } else {
                            let loc = self.curr_loc.as_ref().map(|loc| loc.line_col.clone());
                            self.error(
                                "TypeError: Tuple value at this location exceeded the expected tuple length.".to_string(),
                                &loc,
                            );
                            return InferTy::Error;
                        }
                    } else {
                        exp_ty
                    };

                    let Some(val_ty) = val.ty() else {
                        // This arm only matches `Number`/`Boolean`, which always have a type.
                        unreachable!("a resolved Number/Boolean value always has a type")
                    };
                    return if *exp_ty == val_ty {
                        InferTy::Known(val_ty)
                    } else if exp_ty.can_implicitly_cast() && val_ty.can_implicitly_cast() {
                        match val.implicit_cast(exp_ty) {
                            Ok(_) => val.ty().into(),
                            Err(msg) => {
                                let loc = self.curr_loc.as_ref().map(|loc| loc.line_col.clone());
                                self.error(
                                    format!("CastError: Cannot implicitly cast {msg}. Please add an explicit cast."),
                                    &loc,
                                );
                                InferTy::Error
                            }
                        }
                    } else {
                        InferTy::Error
                    };
                }
                val.ty().into()
            }
            Value::Tuple { ty, vals } => {
                let cast_to_elems: Option<&Vec<DataType>> = match exp {
                    Some(DataType::Tuple { ty_info }) => Some(ty_info),
                    _ => None,
                };
                let mut tys: Vec<DataType> = Vec::with_capacity(vals.len());
                for (index, val) in vals.iter_mut().enumerate() {
                    let elem_cast_to = cast_to_elems.and_then(|tys| {
                        if index >= tys.len() {
                            let loc = self.curr_loc.as_ref().map(|l| l.line_col.clone());
                            self.error(
                                format!(
                                    "TypeError: Tuple value at this location exceeded the expected tuple length of: {}.",
                                    tys.len()
                                ),
                                &loc,
                            );
                            None
                        } else {
                            Some(&tys[index])
                        }
                    });
                    match self.check_expr(val, elem_cast_to) {
                        InferTy::Known(t) => tys.push(t),
                        InferTy::Error => return InferTy::Error,
                    }
                }
                let tuple_ty = DataType::Tuple { ty_info: tys };
                *ty = tuple_ty.clone();
                InferTy::Known(tuple_ty)
            }
            Value::Str { .. } | Value::Bytes { .. } | Value::U32U32Map { .. } => val.ty().into(),
        }
    }

    fn check_intrinsic_call(
        &mut self,
        intrinsic: &dyn intrinsics::Intrinsic,
        fn_name: &str,
        actual_param_tys: &[Option<DataType>],
        args: &mut [Expr],
        call_loc: &Option<LineColLocation>,
    ) -> InferTy {
        let actual_tys: Vec<DataType> = actual_param_tys.iter().flatten().cloned().collect();
        let sig = intrinsic.signature();
        let matches_sig = sig.params.len() == actual_tys.len()
            && sig
                .params
                .iter()
                .zip(&actual_tys)
                .all(|(param, a)| param.ty.accepts(a));
        if !matches_sig {
            let arg_tys = actual_tys
                .iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            self.error(
                format!("no matching signature for `{fn_name}` with argument types ({arg_tys})"),
                call_loc,
            );
            return InferTy::Known(sig.ret.resolve());
        }
        // Coerce each `Exact` param's arg via the shared cast helper.
        for (i, param) in sig.params.iter().enumerate() {
            if let ParamTy::Exact(expected) = &param.ty {
                if let Some(Some(actual)) = actual_param_tys.get(i) {
                    if expected != actual {
                        let arg = args.get_mut(i).unwrap();
                        let arg_loc = arg.loc().clone().unwrap();
                        attempt_implicit_cast(
                            arg,
                            expected,
                            actual,
                            &Some(arg_loc.line_col),
                            "value",
                            self.err,
                        );
                    }
                }
            }
        }
        InferTy::Known(sig.ret.resolve())
    }

    /// Resolve a call's `CallKind` from its obj-receiver; `None` (with a diagnostic) on failure.
    fn resolve_call_kind(
        &mut self,
        obj_receiver: Option<String>,
        fn_name: &str,
        annotation: Option<Annotation>,
        loc: &Option<Location>,
    ) -> Option<CallKind> {
        match obj_receiver {
            Some(obj_name) => {
                let obj_rec = self
                    .table
                    .lookup(&obj_name)
                    .and_then(|id| self.table.get_record(id))
                    .cloned();
                match obj_rec {
                    Some(Record::Library { fns, .. }) => {
                        let Some(rec_id) = fns.get(fn_name).copied() else {
                            self.error("Could not find function for the invocation", loc);
                            return None;
                        };
                        Some(CallKind::Lib {
                            rec_id,
                            lib_name: obj_name,
                            annotation,
                        })
                    }
                    Some(Record::Var {
                        ty, def: var_def, ..
                    }) => {
                        // Receiver of a type-util method (e.g. `s.len()`).
                        // Check if called in an invalid var init context.
                        self.reject_probe_local_read_in_persistent_init(&obj_name, loc);
                        if intrinsics::lookup_method(&ty, fn_name).is_none() {
                            self.error("Could not find function for the invocation", loc);
                            return None;
                        }
                        Some(CallKind::TypeUtil {
                            receiver_var: obj_name,
                            receiver_ty: ty,
                            receiver_def: var_def,
                        })
                    }
                    _ => {
                        self.error(
                            format!("Could not find variable `{obj_name}` that this function was called on"),
                            loc,
                        );
                        None
                    }
                }
            }
            None => {
                if intrinsics::lookup_global(fn_name).is_some() {
                    Some(CallKind::Intrinsic {
                        name: fn_name.to_string(),
                    })
                } else {
                    let (rec_id_opt, _, context) = self.table.lookup_with_context(fn_name);
                    let Some(rec_id) = rec_id_opt
                        .filter(|id| matches!(self.table.get_record(*id), Some(Record::Fn { .. })))
                    else {
                        self.error(format!("No function named `{fn_name}` is in scope"), loc);
                        return None;
                    };
                    Some(CallKind::Global { rec_id, context })
                }
            }
        }
    }

    /// Build the callee's signature; `None` if the backing record is missing.
    fn callee_signature(
        &mut self,
        kind: &CallKind,
        intrinsic: Option<&'static dyn intrinsics::Intrinsic>,
    ) -> Option<CalleeSig> {
        if let Some(intrinsic) = intrinsic {
            let sig = intrinsic.signature();
            let params = sig
                .params
                .iter()
                .map(|p| match &p.ty {
                    ParamTy::Exact(t) => Some(t.clone()),
                    ParamTy::Constrained(_) => None,
                })
                .collect();
            return Some(CalleeSig {
                params,
                ret_ty: InferTy::Known(sig.ret.resolve()),
                def: intrinsic.definition(),
                runnable_in_report_decl_init: sig.runnable_in_report_decl_init,
                loc: None,
            });
        }

        let rec_id = match kind {
            CallKind::Global { rec_id, .. } | CallKind::Lib { rec_id, .. } => *rec_id,
            _ => unreachable!("record-backed call expected here"),
        };
        let rec = self.table.get_record(rec_id)?;
        match rec {
            Record::Fn {
                params,
                ret_ty,
                runnable_in_report_decl_init,
                def,
                loc,
                ..
            } => {
                let mut expected_param_tys = vec![];
                for param in params {
                    if let Some(Record::Var { ty, .. }) = self.table.get_record(*param) {
                        expected_param_tys.push(Some(ty.clone()));
                    }
                }
                Some(CalleeSig {
                    params: expected_param_tys,
                    ret_ty: InferTy::Known(ret_ty.clone()),
                    def: *def,
                    runnable_in_report_decl_init: *runnable_in_report_decl_init,
                    loc: loc.clone(),
                })
            }
            Record::LibFn {
                name,
                params,
                results,
                def,
                loc,
                ..
            } => {
                let ret_ty = if results.len() > 1 {
                    let qualifier = kind.obj_prefix().unwrap_or("<unknown>");
                    // `rec` holds a live immutable borrow of `self.table`, so emit
                    // via the `self.err` field directly (disjoint borrow).
                    self.err.type_check_error(
                        format!(
                            "library functions with multiple return values are not supported: {qualifier}.{name}"
                        ),
                        &loc.line_col(),
                    );
                    InferTy::Error
                } else if results.is_empty() {
                    InferTy::Known(DataType::empty_tuple())
                } else {
                    InferTy::Known(results.first().unwrap().clone())
                };
                let expected_param_tys = params.iter().map(|p| Some(p.clone())).collect();
                Some(CalleeSig {
                    params: expected_param_tys,
                    ret_ty,
                    def: *def,
                    runnable_in_report_decl_init: true,
                    loc: loc.clone(),
                })
            }
            other => {
                panic!("Got unexpected record type: {:?}", other)
            }
        }
    }

    /// Call context checks: `@static`-ness and whether the call is allowed in this scope.
    fn check_call_context(
        &mut self,
        kind: &CallKind,
        annotation_is_static: bool,
        sig: &CalleeSig,
        fn_name: &str,
    ) {
        if matches!(kind, CallKind::Global { .. } | CallKind::Intrinsic { .. })
            && annotation_is_static
            && sig.def != CompilerStatic
        {
            self.error(
                format!(
                    "`@static` requires a statically-definable function; `{fn_name}` cannot be evaluated at compile time"
                ),
                &sig.loc,
            );
        }

        if matches!(kind, CallKind::Global { .. })
            && self.in_script_global
            && !(sig.def == CompilerDynamic || sig.def == CompilerStatic)
        {
            //check if in global state and if is_comp_defined is false --> not allowed if both are the case
            self.error(
                "Function calls to user def functions are not allowed in the global state of the script"
                    .to_owned(),
                &sig.loc,
            );
            //continue to check for other errors even after emitting this one
        } else if !self.in_script_global
            && self.restrict_probe_local_state
            && !sig.runnable_in_report_decl_init
        {
            self.error(
                "Cannot use a non-static compiler function to initialize this variable with special scoping. Hint: split out the variable's initialization from the declaration.".to_string(),
                &sig.loc,
            );
        }
    }

    /// Arity + argument-type checking (with implicit coercion); returns the result type.
    fn check_call_args(
        &mut self,
        sig: &CalleeSig,
        actual_param_tys: &[Option<DataType>],
        args: &mut [Expr],
        intrinsic: Option<&'static dyn intrinsics::Intrinsic>,
        fn_name: &str,
        call_loc: &Option<LineColLocation>,
    ) -> InferTy {
        if sig.def != Definition::User && sig.params.len() != actual_param_tys.len() {
            let noun = if sig.params.len() == 1 {
                "argument"
            } else {
                "arguments"
            };
            self.error(
                format!(
                    "`{fn_name}` expects {} {noun}, found {}",
                    sig.params.len(),
                    actual_param_tys.len()
                ),
                call_loc,
            );
            return sig.ret_ty.clone();
        }

        // check against the intrinsic's signature
        if let Some(intrinsic) = intrinsic {
            return self.check_intrinsic_call(intrinsic, fn_name, actual_param_tys, args, call_loc);
        }

        for (i, (expected, actual)) in sig.params.iter().zip(actual_param_tys.iter()).enumerate() {
            match (expected, actual) {
                (Some(expected), Some(actual)) => {
                    // if actual is a tuple, it's not structurally equal
                    if expected != actual {
                        let arg = args.get_mut(i).unwrap();
                        let arg_loc = arg.loc().clone().unwrap();
                        if expected.can_implicitly_cast() && actual.can_implicitly_cast() {
                            // try to implicitly do a cast here
                            if let Err(msg) = arg.implicit_cast(expected) {
                                self.error(msg, &Some(arg_loc.line_col))
                            }
                        } else {
                            self.error(
                                format!(
                                    "Expected type {:?} param {}, got {:?}",
                                    expected, i, actual
                                ),
                                &Some(arg_loc.line_col),
                            );
                        }
                    }
                }
                _ => {
                    self.error("Can't get type of argument".to_owned(), &sig.loc);
                }
            }
        }

        sig.ret_ty.clone()
    }

    /// Synthesize an expression's type with no coercion target (inference mode).
    fn synth(&mut self, expr: &mut Expr) -> InferTy {
        self.check_expr(expr, None)
    }

    /// Check an expression against an expected type (checking mode): the expected
    /// type guides implicit coercion of the expression toward it.
    fn check(&mut self, expr: &mut Expr, expected: &DataType) -> InferTy {
        self.check_expr(expr, Some(expected))
    }

    fn check_expr(&mut self, expr: &mut Expr, exp: Option<&DataType>) -> InferTy {
        match expr {
            Expr::Primitive { val, loc } => {
                self.curr_loc = loc.clone();
                self.check_value(val, exp)
            }
            Expr::BinOp {
                lhs,
                rhs,
                op,
                done_on,
                ..
            } => {
                let lhs_loc = lhs.line_col();
                let rhs_loc = rhs.line_col();
                // Comparison and logical ops produce bool regardless of context;
                // don't propagate the outer expected type to their operands.
                let operand_exp = match op {
                    BinOp::EQ
                    | BinOp::NE
                    | BinOp::GT
                    | BinOp::LT
                    | BinOp::GE
                    | BinOp::LE
                    | BinOp::And
                    | BinOp::Or => None,
                    _ => exp,
                };
                let lhs_ty_op = self.check_expr(lhs, operand_exp);
                let rhs_ty_op = self.check_expr(rhs, operand_exp);
                if let (InferTy::Known(lhs_ty), InferTy::Known(rhs_ty)) = (lhs_ty_op, rhs_ty_op) {
                    let lhs = Operand {
                        expr: lhs.as_mut(),
                        ty: lhs_ty,
                        loc: lhs_loc,
                    };
                    let rhs = Operand {
                        expr: rhs.as_mut(),
                        ty: rhs_ty,
                        loc: rhs_loc,
                    };
                    // If a type parameter is involved, check the operator against the
                    // var's constraint rather than a concrete type (keeps the body generic).
                    if matches!(lhs.ty, DataType::TypeParam(_))
                        || matches!(rhs.ty, DataType::TypeParam(_))
                    {
                        // `done_on` is the operand type being operated on — the type parameter.
                        *done_on = Some(if matches!(lhs.ty, DataType::TypeParam(_)) {
                            lhs.ty.clone()
                        } else {
                            rhs.ty.clone()
                        });
                        return self.check_typeparam_binop(op, lhs, rhs);
                    }
                    *done_on = Some(lhs.ty.clone());
                    match op {
                        BinOp::Add
                        | BinOp::Subtract
                        | BinOp::Multiply
                        | BinOp::Divide
                        | BinOp::Modulo => self.check_arithmetic_binop(lhs, rhs, exp),
                        BinOp::And | BinOp::Or => {
                            if lhs.ty == DataType::Boolean && rhs.ty == DataType::Boolean {
                                InferTy::Known(DataType::Boolean)
                            } else {
                                self.error(
                                    "Different types for lhs and rhs".to_owned(),
                                    &span(&lhs.loc, &rhs.loc),
                                );
                                InferTy::Error
                            }
                        }
                        BinOp::EQ | BinOp::NE => self.check_comparison_binop(lhs, rhs, false),
                        BinOp::GT | BinOp::LT | BinOp::GE | BinOp::LE => {
                            self.check_comparison_binop(lhs, rhs, true)
                        }
                        BinOp::LShift => self.check_integer_binop("Left shift", lhs, rhs),
                        BinOp::RShift => self.check_integer_binop("Right shift", lhs, rhs),
                        BinOp::BitAnd => self.check_integer_binop("The bitwise AND", lhs, rhs),
                        BinOp::BitOr => self.check_integer_binop("The bitwise OR", lhs, rhs),
                        BinOp::BitXor => self.check_integer_binop("The bitwise XOR", lhs, rhs),
                    }
                } else {
                    InferTy::Error
                }
            }
            Expr::VarId {
                name,
                loc,
                definition,
            } => {
                self.check_bound_var_shadow(name, loc);
                // get type from symbol table
                if let (Some(id), Some(_)) = self.table.lookup_with_scope_id(name) {
                    self.reject_probe_local_read_in_persistent_init(name, loc);
                    if let Some(rec) = self.table.get_record(id) {
                        return if let Record::Var {
                            ty,
                            def,
                            value,
                            liveness,
                            ..
                        } = rec
                        {
                            if matches!(liveness, ValueLiveness::Frame)
                                && (self.in_script_global || self.in_function)
                            {
                                self.error(
                                    format!(
                                        "`{name}` is a `frame` variable and can only be used \
                                         inside a probe body."
                                    ),
                                    loc,
                                );
                                return InferTy::Error;
                            }
                            *definition = *def;
                            if let Some(val) = value {
                                // overwrite with a primitive value expression!
                                *expr = Expr::Primitive {
                                    val: val.clone(),
                                    loc: expr.loc().clone(),
                                };
                            }
                            InferTy::Known(ty.clone())
                        } else if let Record::Library { .. } = rec {
                            InferTy::Known(DataType::Lib)
                        } else {
                            // The identifier resolves to a non-value symbol, so it
                            // can't be used as a variable here.
                            // TODO: make this look up the local-most var (overshadowing should work)
                            let msg = match rec {
                                Record::Mode { .. } => {
                                    format!("`{name}` is a probe mode, not a variable")
                                }
                                _ => format!("`{name}` is not a variable in scope"),
                            };
                            self.error(msg, loc);
                            InferTy::Error
                        };
                    }
                }
                self.error(format!("`{}` not found in symbol table", name), loc);

                InferTy::Error
            }
            Expr::UnOp {
                op,
                expr: inner_expr,
                done_on,
                loc,
            } => {
                // BitwiseNot: result type == operand type, so propagate the expectation
                let inner_exp = if matches!(op, UnOp::BitwiseNot) {
                    exp
                } else {
                    None
                };
                let expr_ty_op = self.check_expr(inner_expr, inner_exp);
                if let InferTy::Known(expr_ty) = expr_ty_op {
                    *done_on = Some(expr_ty.clone());
                    match op {
                        UnOp::Cast { target } => {
                            // Casting to a type parameter (`x as T`) bridges a concrete operand
                            // and a type parameter: its result is that (symbolic) parameter,
                            // resolved per site by the monomorphizer.
                            if let DataType::TypeParam(name) = target {
                                if !self.type_param_constraints.contains_key(name) {
                                    self.error(
                                        format!("Unknown type parameter `{name}` in cast. Hint: declare it in the probe's generic header, e.g. `<{name}: numeric>`."),
                                        loc,
                                    );
                                    return InferTy::Error;
                                }
                                if expr_ty.is_numeric() {
                                    self.record_type_param_requirement(
                                        name,
                                        &GenericConstraint::Numeric,
                                        loc,
                                    );
                                }
                            }
                            // Only numeric/boolean scalars can be cast
                            let castable =
                                |t: &DataType| t.is_numeric() || matches!(t, DataType::Boolean);
                            let known = |t: &DataType| !matches!(t, DataType::TypeParam(_));
                            if known(&expr_ty)
                                && known(target)
                                && (!castable(&expr_ty) || !castable(target))
                            {
                                self.error(
                                    format!("unsupported cast from `{expr_ty}` to `{target}`"),
                                    loc,
                                );
                                return InferTy::Error;
                            }
                            // If the inner expression's type is the same as the cast,
                            // we can remove the cast from the AST!
                            let t = target.clone();
                            InferTy::Known(t)
                        }
                        UnOp::Not => {
                            if expr_ty == DataType::Boolean {
                                InferTy::Known(DataType::Boolean)
                            } else {
                                self.error(
                                    "Not operator can only be applied to boolean".to_owned(),
                                    loc,
                                );
                                InferTy::Error
                            }
                        }
                        UnOp::BitwiseNot => {
                            if matches!(expr_ty, DataType::F32 | DataType::F64) {
                                self.error(
                                    format!(
                                        "The bitwise NOT operation not allowed on type: {}",
                                        expr_ty
                                    ),
                                    loc,
                                );
                                return InferTy::Error;
                            }

                            if expr_ty.is_numeric() {
                                return InferTy::Known(expr_ty);
                            }
                            self.error(
                                format!(
                                    "The bitwise NOT operation not allowed on type: {}",
                                    expr_ty
                                ),
                                loc,
                            );
                            InferTy::Error
                        }
                    }
                } else {
                    self.error(
                        "Can't get type of expr of this unary operation".to_owned(),
                        loc,
                    );
                    InferTy::Error
                }
            }
            Expr::Call {
                fn_target,
                args,
                kind,
                loc,
            } => {
                // Pull the syntactic obj-receiver and annotation from the
                // parser-supplied Pending kind. After flattening ObjCall,
                // each Call is self-contained — there's no ambient
                // obj-context state to thread through the visitor.
                let (obj_receiver, annotation) = match kind {
                    CallKind::Pending {
                        obj_receiver,
                        annotation,
                    } => (obj_receiver.clone(), annotation.clone()),
                    // Already resolved (synthesized by folder/string-utils
                    // post-typecheck). Treat as a global call with no obj.
                    _ => (None, None),
                };
                let call_loc = loc.clone().map(|l| l.line_col);
                let annotation_is_static = annotation.as_ref().is_some_and(|a| a.is_static());

                if annotation.as_ref().is_some_and(|a| a.is_init()) && !self.in_stmt_expr {
                    self.error(
                        "@init must be written as its own statement (e.g. @init foo.bar()), not inside assignments or function calls".to_owned(),
                        loc,
                    );
                    return InferTy::Error;
                }

                let mut actual_param_tys = vec![];
                for arg in args.iter_mut() {
                    match self.synth(arg) {
                        InferTy::Known(ty) => actual_param_tys.push(Some(ty)),
                        _ => {
                            self.error("Can't get type of argument".to_owned(), loc);
                            return InferTy::Error;
                        }
                    }
                }

                let fn_name = match fn_target.as_ref() {
                    Expr::VarId { name, .. } => name,
                    _ => {
                        self.error(
                            "Function target must be a valid identifier.".to_owned(),
                            loc,
                        );
                        return InferTy::Error;
                    }
                };

                // Resolve the call into a fully-determined CallKind based on the
                // obj-receiver from Pending. Downstream passes dispatch on this
                // discriminant without needing any ambient state.
                let Some(resolved_kind) =
                    self.resolve_call_kind(obj_receiver, fn_name, annotation, loc)
                else {
                    return InferTy::Error;
                };

                let intrinsic: Option<&'static dyn intrinsics::Intrinsic> = match &resolved_kind {
                    CallKind::Intrinsic { name } => intrinsics::lookup_global(name),
                    CallKind::TypeUtil { receiver_ty, .. } => {
                        intrinsics::lookup_method(receiver_ty, fn_name)
                    }
                    _ => None,
                };
                *kind = resolved_kind;

                let Some(sig) = self.callee_signature(kind, intrinsic) else {
                    return InferTy::Error;
                };

                self.check_call_context(kind, annotation_is_static, &sig, fn_name);
                self.check_call_args(&sig, &actual_param_tys, args, intrinsic, fn_name, &call_loc)
            }
            Expr::MapGet { map, key, loc } => {
                self.reject_probe_local_read_in_persistent_init(map, loc);
                //ensure that map is a map, then get the other stuff from the map info
                let map_ty = self.lookup_var_type(map, loc);
                let key_ty = self.synth(key);
                match (map_ty.clone(), key_ty.clone()) {
                    (InferTy::Error, _) | (_, InferTy::Error) => {
                        self.error("Can't get type of map or key".to_owned(), loc);
                        InferTy::Error
                    }
                    _ => {
                        //we know that the types are all "Known"
                        let key_ty = key_ty.known().unwrap();
                        let map_ty = map_ty.known().unwrap();
                        if let DataType::Map {
                            key_ty: map_key_ty,
                            val_ty,
                        } = map_ty
                        {
                            //ensure that the key_ty matches and the val_ty matches
                            if key_ty != *map_key_ty {
                                let key_loc = key.loc().clone().unwrap();
                                if key_ty.can_implicitly_cast() && map_key_ty.can_implicitly_cast()
                                {
                                    // try to implicitly do a cast here
                                    if let Err(msg) = key.implicit_cast(map_key_ty.as_ref()) {
                                        self.error(msg, &Some(key_loc.line_col))
                                    } else {
                                        return InferTy::Known(*val_ty);
                                    }
                                } else {
                                    self.error(
                                        format!("Type Mismatch, expected key type: {:?}, actual key type:{:?}", map_key_ty, key_ty),
                                        &Some(key_loc.line_col),
                                    );
                                }
                                return InferTy::Error;
                            }
                            InferTy::Known(*val_ty)
                        } else {
                            self.error("Expected Map type".to_string(), loc);
                            InferTy::Error
                        }
                    }
                }
            }
            Expr::TupleGet { tuple, index, loc } => {
                let tuple_ty = self.synth(tuple);
                match tuple_ty {
                    InferTy::Known(DataType::Tuple { ty_info }) => {
                        let idx = *index as usize;
                        if idx < ty_info.len() {
                            InferTy::Known(ty_info[idx].clone())
                        } else {
                            self.error(
                                format!(
                                    "Tuple index {} out of bounds (tuple has {} elements)",
                                    index,
                                    ty_info.len()
                                ),
                                loc,
                            );
                            InferTy::Error
                        }
                    }
                    InferTy::Error => InferTy::Error,
                    InferTy::Known(other_ty) => {
                        self.error(
                            format!("Expected tuple type for element access, got {:?}", other_ty),
                            loc,
                        );
                        InferTy::Error
                    }
                }
            }
            Expr::Ternary {
                cond,
                conseq,
                alt,
                ty,
                ..
            } => {
                // Condition is always boolean — no cast target to propagate.
                let cond_ty = self.synth(cond);
                //have to clone before the "if let" block
                let cond_ty_clone = cond_ty.clone();
                if let InferTy::Known(ty) = cond_ty {
                    if ty != DataType::Boolean {
                        self.error(
                            format!(
                                "Condition must be of type boolean, found {:?}",
                                cond_ty_clone.known().unwrap()
                            )
                            .to_owned(),
                            &Some(cond.loc().clone().unwrap().line_col),
                        );
                    }
                }

                // Branches inherit the expectation from the enclosing assignment (if any).
                let conseq_ty = self.check_expr(conseq, exp);
                let alt_ty = self.check_expr(alt, exp);

                match (alt_ty, conseq_ty.clone()) {
                    (InferTy::Known(alt_t), InferTy::Known(conseq_t)) => {
                        if alt_t == conseq_t {
                            *ty = Some(alt_t.clone());
                            conseq_ty
                        } else {
                            self.error(
                                "Consequent and alternative must have the same type".to_owned(),
                                &span(conseq.as_ref(), alt.as_ref()),
                            );
                            InferTy::Error
                        }
                    }
                    _ => InferTy::Error,
                }
            }
        }
    }
}

impl VerifierVisitorTyped for TypeChecker<'_> {
    fn enter_scope_by_id(&mut self, id: usize) {
        self.table.enter_scope_by_id(id);
    }

    fn pop_scope(&mut self) {
        self.table.pop_scope();
    }

    fn get_rule_tracker_mut(&mut self) -> &mut RuleTracker {
        &mut self.rule_tracker
    }

    fn before_children_package(&mut self, _package: &mut Package) {
        self.err
            .update_match_rule(self.rule_tracker.get_opt_owned());
    }

    fn before_children_event(&mut self, _event: &mut Event) {
        self.err
            .update_match_rule(self.rule_tracker.get_opt_owned());
    }
}

impl WhammVisitorMut<Option<InferTy>> for TypeChecker<'_> {
    fn visit_whamm(&mut self, whamm: &mut Whamm) -> Option<InferTy> {
        // not printing events and globals now
        self.table.reset();

        // since the fn child comes first, we enter the named scope after
        // getting into user defined function and scripts
        // not entering scopes here

        // skip the compiler defined functions
        // we only need to type check user defined functions

        whamm.scripts.iter_mut().for_each(|script| {
            self.visit_script(script);
        });

        None
    }
    fn visit_script(&mut self, script: &mut Script) -> Option<InferTy> {
        self.table.enter_named_scope(&script.id.to_string());
        if !script.has_probes() {
            self.error(
                "a script must contain at least one probe".to_string(),
                &None::<Location>,
            );
        }
        self.in_script_global = true;
        script.global_stmts.iter_mut().for_each(|stmt| {
            self.visit_stmt_global(stmt);
        });
        self.in_script_global = false;
        self.in_function = true;
        script.fns.iter_mut().for_each(|function| {
            self.visit_fn(function);
        });
        self.in_function = false;

        script.providers.iter_mut().for_each(|(_, provider)| {
            self.visit_provider(provider);
        });

        for group in script.groups.iter_mut() {
            self.visit_group(group);
        }

        self.table.exit_scope();
        None
    }

    fn visit_group(&mut self, group: &mut Group) -> Option<InferTy> {
        self.table.enter_scope_by_id(group.scope_id);

        self.in_script_global = true;
        group.global_stmts.iter_mut().for_each(|stmt| {
            self.visit_stmt_global(stmt);
        });
        self.in_script_global = false;

        self.in_function = true;
        group.fns.iter_mut().for_each(|function| {
            self.visit_fn(function);
        });
        self.in_function = false;

        group.providers.iter_mut().for_each(|(_, provider)| {
            self.visit_provider(provider);
        });

        for nested in group.groups.iter_mut() {
            self.visit_group(nested);
        }

        self.table.pop_scope();
        None
    }

    fn visit_provider(&mut self, provider: &mut Provider) -> Option<InferTy> {
        self.do_visit_provider(provider)
    }

    fn visit_package(&mut self, package: &mut Package) -> Option<InferTy> {
        self.do_visit_package(package)
    }

    fn visit_event(&mut self, event: &mut Event) -> Option<InferTy> {
        self.do_visit_event(event)
    }

    fn visit_probe(&mut self, probe: &mut Probe) -> Option<InferTy> {
        self.table.enter_scope_by_id(probe.scope_id); // enter probe scope directly
        self.reported_bound_var_shadows.clear();
        self.rule_tracker.push(&format!(":{}", probe.kind.name()));
        self.err
            .update_match_rule(self.rule_tracker.get_opt_owned());

        // Load the probe's declared type parameters so operator checks can reason about
        // them. `type_param_effective` starts equal to the declared constraint and is tightened
        // as the body uses each var.
        self.type_param_constraints = probe.type_params.iter().cloned().collect();
        self.type_param_effective = self.type_param_constraints.clone();

        // type check predicate
        if let Some(predicate) = &mut probe.predicate {
            let predicate_loc = predicate.loc().clone().unwrap();
            if let InferTy::Known(ty) = self.synth(predicate) {
                if ty != DataType::Boolean {
                    self.error(
                        "Predicate must be of type boolean".to_owned(),
                        &Some(predicate_loc.line_col),
                    );
                }
            }
        }

        // type check action
        if let Some(body) = &mut probe.body {
            self.visit_block(body);
        }

        // Write the inferred/validated effective constraints back onto the probe so the
        // rewriting backend can decide which concrete sites each type parameter admits.
        for (name, constraint) in probe.type_params.iter_mut() {
            if let Some(effective) = self.type_param_effective.get(name) {
                *constraint = effective.clone();
            }
        }
        self.type_param_constraints.clear();
        self.type_param_effective.clear();

        self.table.pop_scope(); // exit the probe scope
        self.rule_tracker.pop();
        None
    }

    fn visit_fn(&mut self, function: &mut Fn) -> Option<InferTy> {
        // TODO: not typechecking user defined functions yet
        // type check body
        self.table.enter_named_scope(&function.name.name);
        if let Some(InferTy::Known(check_ret_type)) = self.visit_block(&mut function.body) {
            //figure out how to deal with void functions (return type is ())
            if check_ret_type != function.results {
                self.error(
                    format!(
                        "The function signature for '{}' returns '{:?}', but the body returns '{:?}'",
                        function.name.name, function.results, check_ret_type
                    ),
                    &function.name.loc.clone().map(|l| l.line_col),
                );
            }
        }

        //return the type of the fn
        self.table.exit_scope();
        Some(InferTy::Known(function.results.clone()))
    }

    fn visit_formal_param(&mut self, _param: &mut (Expr, DataType)) -> Option<InferTy> {
        unimplemented!()
    }

    fn visit_block(&mut self, block: &mut Block) -> Option<InferTy> {
        let mut ret_type: Option<DataType> = None;
        let num_statements = block.stmts.len();
        let start_of_range: usize;
        for i in 0..num_statements {
            let temp = self
                .visit_stmt(&mut block.stmts[i])
                .and_then(InferTy::known);
            if temp.is_some() && ret_type.is_none() {
                ret_type = temp;
            } else if ret_type.is_some() {
                start_of_range = i;
                // span the first unreachable statement through the last one
                let loc = span(
                    block.stmts[start_of_range].loc(),
                    block.stmts[num_statements - 1].loc(),
                );
                self.warn(
                    "Unreachable code detected, these statement(s) will not be executed",
                    &loc,
                );
                block.results = ret_type.clone();
                return ret_type.map(InferTy::Known);
            }
        }
        block.results = ret_type.clone();
        //add a check for return statement type matching the function return type if provided
        ret_type.map(InferTy::Known)
    }

    fn visit_stmt(&mut self, stmt: &mut Statement) -> Option<InferTy> {
        if self.in_function {
            if let Statement::VarDecl { modifiers, .. } = stmt {
                if modifiers.is_unshared {
                    self.error(
                        "Special declarations are not allowed in the functions".to_owned(),
                        &stmt.loc().clone().map(|l| l.line_col),
                    );
                    return None;
                }
                if modifiers.is_frame {
                    self.error(
                        "`frame` variables are not allowed in functions: a function body has no \
                         instrumented-function frame to attach to."
                            .to_owned(),
                        &stmt.loc().clone().map(|l| l.line_col),
                    );
                    return None;
                }
            }
        }

        if self.in_script_global {
            match stmt {
                //allow declarations and assignment
                Statement::VarDecl { modifiers, .. } => {
                    if modifiers.is_report {
                        self.has_reports = true;
                    }
                }
                Statement::Assign { .. } | Statement::LibImport { .. } => {}
                // allow function calls
                Statement::Expr {
                    expr: Expr::Call { .. },
                    ..
                } => {}
                _ => {
                    self.error(
                        format!("Only variable declarations, user lib imports, function calls, library function calls, and assignment are allowed in the global scope, found: {:?}", stmt),
                        &stmt.loc().clone().map(|l| l.line_col),
                    );
                    return None;
                }
            }
        }
        match stmt {
            Statement::Assign { var_id, expr, .. } => {
                // change type in symbol table?
                let full_loc = span(var_id.loc(), expr.loc());
                let rhs_loc = expr.line_col();
                // The lhs is not a restricted var-init context (statements never run under a
                // restricted initializer), so check it with the base context.
                let lhs_ty_op = self.synth(var_id);

                // When the rhs is `expr as T` and T matches the lhs type, the cast already
                // handles the coercion — pass None so inner expressions check self-compatibility.
                // Otherwise pass the lhs type as the cast target to guide implicit casting.
                let effective_cast_to: Option<DataType> = match &lhs_ty_op {
                    InferTy::Known(lhs_ty) => {
                        if let Expr::UnOp {
                            op: UnOp::Cast { target },
                            ..
                        } = expr
                        {
                            if lhs_ty == target {
                                None
                            } else {
                                lhs_ty_op.clone().known()
                            }
                        } else {
                            lhs_ty_op.clone().known()
                        }
                    }
                    InferTy::Error => None,
                };
                let rhs_ty_op = self.check_expr(expr, effective_cast_to.as_ref());

                if let (InferTy::Known(lhs_ty), InferTy::Known(rhs_ty)) = (lhs_ty_op, rhs_ty_op) {
                    if lhs_ty == rhs_ty {
                        // compatible
                    } else if rhs_ty.can_implicitly_cast() && lhs_ty.can_implicitly_cast() {
                        if let Err(msg) = expr.implicit_cast(&lhs_ty) {
                            self.error(msg, &rhs_loc);
                        }
                    } else {
                        // using a struct in parser to merge two locations
                        self.error(
                            format!("Type Mismatch, lhs:{:?}, rhs:{:?}", lhs_ty, rhs_ty),
                            &full_loc,
                        );
                    }
                }
                None
            }
            Statement::VarDecl {
                ty,
                name,
                definition,
                modifiers,
                init,
                loc,
            } => {
                if modifiers.is_report {
                    self.has_reports = true;
                }
                //check that if type is map, key_ty is not a map
                if let DataType::Map { key_ty, .. } = ty {
                    if let DataType::Map { .. } = key_ty.as_ref() {
                        self.error("Map keys cannot be maps".to_owned(), loc);
                        return None;
                    }
                }
                // TODO: handle string map values
                if let DataType::Map { val_ty, .. } = ty {
                    if let DataType::Str = val_ty.as_ref() {
                        self.error(
                            "Maps with `str` values are not yet supported".to_owned(),
                            loc,
                        );
                        return None;
                    }
                }
                //check to make sure that that if tuple, doesn't contain a map
                if let DataType::Tuple { ty_info } = ty {
                    if ty_info.is_empty() {
                        self.error(
                            "variables cannot have the empty-tuple type `()`".to_string(),
                            loc,
                        );
                        return None;
                    }
                    for elem_ty in ty_info {
                        if let DataType::Map { .. } = elem_ty {
                            self.error("Tuples cannot contain maps".to_owned(), loc);
                            return None;
                        }
                    }
                }

                if modifiers.is_mem_backed() && !self.ty_storable_in_linear_memory(ty) {
                    self.error(
                        format!(
                            "the type of variable that `{name}` uses (report/unshared/etc.) must be representable in memory, but its data type (`{ty}`) has no such representation."
                        ),
                        loc,
                    );
                    return None;
                }
                if !self.in_script_global {
                    let liveness = ValueLiveness::for_decl(modifiers, ty);
                    self.add_local(ty.to_owned(), name.to_owned(), *definition, liveness, loc);
                }
                if let Some(init_expr) = init {
                    self.restrict_probe_local_state = true;
                    self.check(init_expr, ty);
                    self.restrict_probe_local_state = false;
                }
                None
            }
            Statement::Expr { expr, .. } => {
                self.in_stmt_expr = true;
                self.synth(expr);
                self.in_stmt_expr = false;
                None
            }
            Statement::Return { expr, loc: _loc } => Some(self.synth(expr)),
            Statement::If {
                cond, conseq, alt, ..
            } => {
                if let InferTy::Known(cond_ty) = self.synth(cond) {
                    if cond_ty != DataType::Boolean {
                        self.error(
                            format!("Condition must be of type boolean, found {:?}", cond_ty),
                            &Some(cond.loc().clone().unwrap().line_col),
                        );
                    }
                }
                let ret_conseq = self.visit_block(conseq).and_then(InferTy::known);
                let ret_alt = self.visit_block(alt).and_then(InferTy::known);
                if ret_conseq == ret_alt {
                    ret_conseq.map(InferTy::Known)
                } else {
                    let empty_tuple = Some(DataType::empty_tuple());
                    match (&ret_conseq, &ret_alt) {
                        (None, _) | (_, None) => None,
                        (c, _) if *c == empty_tuple => empty_tuple.map(InferTy::Known),
                        (_, a) if *a == empty_tuple => empty_tuple.map(InferTy::Known),
                        (_, _) => {
                            self.error(
                                "Return type of if and else blocks do not match".to_owned(),
                                &span(conseq.loc(), alt.loc()),
                            );
                            None
                        }
                    }
                }
            }
            Statement::SetMap { map, key, val, loc } => {
                //ensure that map is a map, then get the other stuff from the map info
                let map_ty = self.lookup_var_type(map, loc);
                let key_ty = self.synth(key);
                let val_ty = self.synth(val);
                match (map_ty.clone(), key_ty.clone(), val_ty.clone()) {
                    (InferTy::Error, _, _) | (_, InferTy::Error, _) | (_, _, InferTy::Error) => {
                        self.error("Can't get type of map, key or value".to_owned(), loc);
                        return None;
                    }
                    _ => {
                        //we know that the types are all "Known"
                        let key_ty = key_ty.known().unwrap();
                        let val_ty = val_ty.known().unwrap();
                        let map_ty = map_ty.known().unwrap();
                        if let DataType::Map {
                            key_ty: map_key_ty,
                            val_ty: map_val_ty,
                        } = map_ty
                        {
                            //ensure that the key_ty matches and the val_ty matches
                            if key_ty != *map_key_ty {
                                let key_loc = Some(key.loc().clone().unwrap().line_col);
                                attempt_implicit_cast(
                                    key,
                                    &map_key_ty,
                                    &key_ty,
                                    &key_loc,
                                    "key",
                                    self.err,
                                );
                                return None;
                            }
                            if val_ty != *map_val_ty {
                                let val_loc = Some(val.loc().clone().unwrap().line_col);
                                attempt_implicit_cast(
                                    val,
                                    &map_val_ty,
                                    &val_ty,
                                    &val_loc,
                                    "val",
                                    self.err,
                                );
                                return None;
                            }
                        } else {
                            self.error("Expected Map type".to_string(), loc);
                            return None;
                        }
                    }
                }
                None
            }
            Statement::Scope {
                block, scope_id, ..
            } => {
                // Type-check the block body within its own lexical scope so that
                // locals declared inside are bounded to it.
                self.table.enter_scope_by_id(*scope_id);
                let ret = self.visit_block(block);
                self.table.pop_scope();
                ret
            }
            _ => {
                self.err.add_internal_error(
                    &format!("Should already be handled: {stmt:?}"),
                    stmt.loc(),
                );
                None
            }
        }
    }

    fn visit_stmt_global(&mut self, stmt: &mut Statement) -> Option<InferTy> {
        match stmt {
            Statement::LibImport { .. } => None,
            _ => self.visit_stmt(stmt),
        }
    }

    fn visit_expr(&mut self, expr: &mut Expr) -> Option<InferTy> {
        Some(self.synth(expr))
    }

    fn visit_value(&mut self, val: &mut Value) -> Option<InferTy> {
        Some(self.check_value(val, None))
    }
}

trait Spanned {
    fn line_col(&self) -> Option<LineColLocation>;
}
impl Spanned for LineColLocation {
    fn line_col(&self) -> Option<LineColLocation> {
        Some(self.clone())
    }
}
impl Spanned for Option<LineColLocation> {
    fn line_col(&self) -> Option<LineColLocation> {
        self.clone()
    }
}
impl Spanned for Location {
    fn line_col(&self) -> Option<LineColLocation> {
        Some(self.line_col.clone())
    }
}
impl Spanned for Option<Location> {
    fn line_col(&self) -> Option<LineColLocation> {
        self.as_ref().map(|l| l.line_col.clone())
    }
}
impl Spanned for Expr {
    fn line_col(&self) -> Option<LineColLocation> {
        self.loc().line_col()
    }
}
impl Spanned for Statement {
    fn line_col(&self) -> Option<LineColLocation> {
        self.loc().line_col()
    }
}

/// The span covering both `a` and `b` (or whichever side has a location).
fn span<A: Spanned + ?Sized, B: Spanned + ?Sized>(a: &A, b: &B) -> Option<LineColLocation> {
    match (a.line_col(), b.line_col()) {
        (Some(x), Some(y)) => Some(Location::from(&x, &y, None).line_col),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn attempt_implicit_cast(
    to_cast: &mut Expr,
    exp_ty: &DataType,
    actual_ty: &DataType,
    loc: &Option<LineColLocation>,
    name_in_err: &str,
    err: &mut ErrorGen,
) -> bool {
    if exp_ty.can_implicitly_cast() && actual_ty.can_implicitly_cast() {
        // try to implicitly do a cast here
        return if let Err(msg) = to_cast.implicit_cast(exp_ty) {
            err.type_check_error(msg, loc);
            false
        } else {
            true
        };
    } else {
        err.type_check_error(
            format!(
                "Type Mismatch, expected {name_in_err} type: {:?}, actual {name_in_err} type: {:?}",
                exp_ty, actual_ty
            ),
            loc,
        );
    }
    false
}
