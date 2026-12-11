//! Registry of whamm's builtins and type methods.

use crate::generator::ast::StackReq;
use crate::parser::generic_constraint::GenericConstraint;
use crate::parser::types::{DataType, Definition};

mod defs;

pub use defs::{
    ActiveDataLen, ActiveDataStart, BytesAddr, BytesLen, MemSize, Memid, PageSize, StrAddr,
    StrContains, StrEndsWith, StrLen, StrStartsWith,
};

/// All registered intrinsics.
pub fn intrinsics() -> &'static [&'static dyn Intrinsic] {
    static REGISTRY: &[&dyn Intrinsic] = &[
        &defs::Memid,
        &defs::PageSize,
        &defs::ActiveDataStart,
        &defs::ActiveDataLen,
        &defs::MemSize,
        &defs::Memcpy,
        &defs::WriteStr,
        &defs::ReadStr,
        &defs::StrCmp,
        &defs::StrContainsFn,
        &defs::StrLen,
        &defs::StrAddr,
        &defs::StrContains,
        &defs::StrStartsWith,
        &defs::StrEndsWith,
        &defs::BytesAddr,
        &defs::BytesLen,
    ];
    REGISTRY
}

/// Look up a global builtin by name.
pub fn lookup_global(name: &str) -> Option<&'static dyn Intrinsic> {
    intrinsics()
        .iter()
        .copied()
        .find(|i| matches!(i.namespace(), Namespace::Global) && i.name() == name)
}

/// Look up a type method by its receiver type and name.
pub fn lookup_method(receiver_ty: &DataType, name: &str) -> Option<&'static dyn Intrinsic> {
    intrinsics().iter().copied().find(|i| {
        i.name() == name
            && matches!(i.namespace(), Namespace::Method(ReceiverClass::Exact(t)) if &t == receiver_ty)
    })
}

pub trait Intrinsic: Sync {
    fn name(&self) -> &'static str;
    fn namespace(&self) -> Namespace;
    fn signature(&self) -> Signature;
    /// How this intrinsic is lowered
    fn definition(&self) -> Definition;
    fn docs(&self) -> &'static str;
}

/// Where an intrinsic can be invoked from.
#[derive(Clone)]
pub enum Namespace {
    /// A bare global call: `memid(..)`, `memcpy(..)`.
    Global,
    /// A method on a receiver value: `s.len()`.
    Method(ReceiverClass),
}

#[derive(Clone)]
pub enum ReceiverClass {
    Exact(DataType),
    // future: Subtype(..) once GC ref/struct/array types land.
}

pub struct Signature {
    pub params: Vec<Param>,
    pub ret: RetTy,
    pub req_args: StackReq,
    // TODO: verify we actually need this (wouldn't it just be whether this can be folded?)
    pub runnable_in_report_decl_init: bool,
}

pub struct Param {
    pub name: &'static str,
    pub ty: ParamTy,
}

#[derive(Clone)]
pub enum ParamTy {
    Exact(DataType),
    /// A constraint from the generic lattice
    Constrained(GenericConstraint),
}
impl ParamTy {
    /// Whether an actual argument type satisfies this parameter.
    pub(crate) fn accepts(&self, actual: &DataType) -> bool {
        match self {
            ParamTy::Exact(expected) => {
                expected == actual
                    || (expected.can_implicitly_cast() && actual.can_implicitly_cast())
            }
            ParamTy::Constrained(c) => c.admits(actual),
        }
    }
}

/// The return type of a signature.
#[derive(Clone)]
pub enum RetTy {
    Fixed(DataType),
    // future: Derived(fn(&[DataType]) -> DataType) for GC methods like
    // `array<T>.get() -> T`.
}
impl RetTy {
    pub fn resolve(&self) -> DataType {
        match self {
            RetTy::Fixed(ty) => ty.clone(),
        }
    }
}
