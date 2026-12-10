//! The concrete intrinsic definitions.

use crate::generator::ast::StackReq;
use crate::parser::generic_constraint::GenericConstraint;
use crate::parser::intrinsics::{
    Intrinsic, Namespace, Param, ParamTy, ReceiverClass, RetTy, Signature,
};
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

/// `str.len() -> u32`: the length of the string in bytes.
pub struct StrLen;
impl Intrinsic for StrLen {
    fn name(&self) -> &'static str {
        "len"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Method(ReceiverClass::Exact(DataType::Str))
    }
    fn signature(&self) -> Signature {
        u32_method_sig()
    }
}

/// `str.addr() -> u32`: the address of the string in instrumentation memory.
pub struct StrAddr;
impl Intrinsic for StrAddr {
    fn name(&self) -> &'static str {
        "addr"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Method(ReceiverClass::Exact(DataType::Str))
    }
    fn signature(&self) -> Signature {
        u32_method_sig()
    }
}

/// `str.contains(pattern: str) -> bool`.
pub struct StrContains;
impl Intrinsic for StrContains {
    fn name(&self) -> &'static str {
        "contains"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Method(ReceiverClass::Exact(DataType::Str))
    }
    fn signature(&self) -> Signature {
        str_predicate_sig("pattern")
    }
}

/// `str.starts_with(prefix: str) -> bool`.
pub struct StrStartsWith;
impl Intrinsic for StrStartsWith {
    fn name(&self) -> &'static str {
        "starts_with"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Method(ReceiverClass::Exact(DataType::Str))
    }
    fn signature(&self) -> Signature {
        str_predicate_sig("prefix")
    }
}

/// `str.ends_with(suffix: str) -> bool`.
pub struct StrEndsWith;
impl Intrinsic for StrEndsWith {
    fn name(&self) -> &'static str {
        "ends_with"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Method(ReceiverClass::Exact(DataType::Str))
    }
    fn signature(&self) -> Signature {
        str_predicate_sig("suffix")
    }
}

/// `bytes.addr() -> u32`: the address of the bytes in instrumentation memory.
pub struct BytesAddr;
impl Intrinsic for BytesAddr {
    fn name(&self) -> &'static str {
        "addr"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Method(ReceiverClass::Exact(DataType::Bytes))
    }
    fn signature(&self) -> Signature {
        u32_method_sig()
    }
}

/// `bytes.len() -> u32`: the length of the bytes.
pub struct BytesLen;
impl Intrinsic for BytesLen {
    fn name(&self) -> &'static str {
        "len"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Method(ReceiverClass::Exact(DataType::Bytes))
    }
    fn signature(&self) -> Signature {
        u32_method_sig()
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

fn u32_method_sig() -> Signature {
    Signature {
        params: vec![],
        ret: RetTy::Fixed(DataType::U32),
        req_args: StackReq::None,
        runnable_in_report_decl_init: true,
    }
}

fn str_predicate_sig(arg_name: &'static str) -> Signature {
    Signature {
        params: vec![Param {
            name: arg_name,
            ty: ParamTy::Exact(DataType::Str),
        }],
        ret: RetTy::Fixed(DataType::Boolean),
        req_args: StackReq::None,
        runnable_in_report_decl_init: true,
    }
}
