//! The concrete intrinsic definitions.

use crate::generator::ast::StackReq;
use crate::parser::generic_constraint::GenericConstraint;
use crate::parser::intrinsics::{Intrinsic, Namespace, Param, ParamTy, RetTy, Signature};
use crate::parser::types::DataType;

/// `memid(<T: MemSource>) -> u32`: the id of the memory backing an imported
/// library handle, or the instrumentation memory holding a `str`/`bytes`.
pub struct Memid;
impl Intrinsic for Memid {
    fn name(&self) -> &'static str {
        "memid"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Global
    }
    fn signature(&self) -> Signature {
        Signature {
            params: vec![Param {
                name: "value",
                ty: ParamTy::Constrained(GenericConstraint::TypeClass("MemSource")),
            }],
            ret: RetTy::Fixed(DataType::U32),
            req_args: StackReq::None,
            runnable_in_report_decl_init: true,
        }
    }
}

/// `page_size(memid: u32) -> u32`: the page size of the given memory, in KiB.
pub struct PageSize;
impl Intrinsic for PageSize {
    fn name(&self) -> &'static str {
        "page_size"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Global
    }
    fn signature(&self) -> Signature {
        mem_builtin_sig()
    }
}

/// `active_data_start(memid: u32) -> u32`: the starting address of the union of
/// all active data segments for the given memory.
pub struct ActiveDataStart;
impl Intrinsic for ActiveDataStart {
    fn name(&self) -> &'static str {
        "active_data_start"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Global
    }
    fn signature(&self) -> Signature {
        mem_builtin_sig()
    }
}

/// `active_data_len(memid: u32) -> u32`: the length of the union of all active
/// data segments for the given memory.
pub struct ActiveDataLen;
impl Intrinsic for ActiveDataLen {
    fn name(&self) -> &'static str {
        "active_data_len"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Global
    }
    fn signature(&self) -> Signature {
        mem_builtin_sig()
    }
}

/// `mem_size(memid: u32) -> u32`: the current size of the given memory, in pages.
pub struct MemSize;
impl Intrinsic for MemSize {
    fn name(&self) -> &'static str {
        "mem_size"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Global
    }
    fn signature(&self) -> Signature {
        mem_builtin_sig()
    }
}

fn mem_builtin_sig() -> Signature {
    Signature {
        params: vec![Param {
            name: "memid",
            ty: ParamTy::Exact(DataType::U32),
        }],
        ret: RetTy::Fixed(DataType::U32),
        req_args: StackReq::None,
        runnable_in_report_decl_init: true,
    }
}
