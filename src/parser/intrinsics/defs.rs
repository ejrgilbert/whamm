//! The concrete intrinsic definitions.

use crate::generator::ast::StackReq;
use crate::parser::generic_constraint::GenericConstraint;
use crate::parser::intrinsics::{
    Intrinsic, Namespace, Param, ParamTy, ReceiverClass, RetTy, Signature,
};
use crate::parser::types::{DataType, Definition};

/// `memid(<T: MemSource>) -> u32`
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
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Get the ID of the memory assigned to an imported library."
    }
}

/// `page_size(memid: u32) -> u32`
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
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Get the page size of the specified memory in KiB."
    }
}

/// `active_data_start(memid: u32) -> u32`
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
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Get the starting address for the union of all active data segments for a specific memory in the module."
    }
}

/// `active_data_len(memid: u32) -> u32`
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
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Get the length of the union of all active data segments for a specific memory in the module."
    }
}

/// `mem_size(memid: u32) -> u32`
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
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Get the current size of the specified memory in pages."
    }
}

/// `memcpy(src_mem: u32, src_ptr: u32, dst_mem: u32, dst_ptr: u32, len: u32)`
pub struct Memcpy;
impl Intrinsic for Memcpy {
    fn name(&self) -> &'static str {
        "memcpy"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Global
    }
    fn signature(&self) -> Signature {
        Signature {
            params: vec![
                u32_param("src_mem"),
                u32_param("src_ptr"),
                u32_param("dst_mem"),
                u32_param("dst_ptr"),
                u32_param("len"),
            ],
            ret: RetTy::Fixed(DataType::empty_tuple()),
            req_args: StackReq::None,
            runnable_in_report_decl_init: true,
        }
    }
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Copy a region of bytes from the source to the destination memory."
    }
}

/// `write_str(dst_mem: u32, ptr: i32, s: str)`
pub struct WriteStr;
impl Intrinsic for WriteStr {
    fn name(&self) -> &'static str {
        "write_str"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Global
    }
    fn signature(&self) -> Signature {
        Signature {
            params: vec![
                u32_param("dst_mem"),
                Param {
                    name: "ptr",
                    ty: ParamTy::Exact(DataType::I32),
                },
                Param {
                    name: "s",
                    ty: ParamTy::Exact(DataType::Str),
                },
            ],
            ret: RetTy::Fixed(DataType::empty_tuple()),
            req_args: StackReq::None,
            runnable_in_report_decl_init: true,
        }
    }
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Write a string to the target ptr address of the specified memory."
    }
}

/// `read_str(src_mem: u32, ptr: i32, l: u32) -> str`
pub struct ReadStr;
impl Intrinsic for ReadStr {
    fn name(&self) -> &'static str {
        "read_str"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Global
    }
    fn signature(&self) -> Signature {
        Signature {
            params: vec![
                u32_param("src_mem"),
                Param {
                    name: "ptr",
                    ty: ParamTy::Exact(DataType::I32),
                },
                u32_param("l"),
            ],
            ret: RetTy::Fixed(DataType::Str),
            req_args: StackReq::None,
            runnable_in_report_decl_init: false,
        }
    }
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Read a string of length, l, from the target ptr address of the specified memory."
    }
}

/// `str.len() -> u32`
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
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Get the length of a string."
    }
}

/// `str.addr() -> u32`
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
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Get the address of a string in memory."
    }
}

/// `str.contains(pattern: str) -> bool`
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
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Whether the string has the specified sub-string."
    }
}

/// `str.starts_with(prefix: str) -> bool`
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
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Whether the string has the specified prefix."
    }
}

/// `str.ends_with(suffix: str) -> bool`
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
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Whether the string has the specified suffix."
    }
}

/// `bytes.addr() -> u32`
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
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Get the address of a string in memory."
    }
}

/// `bytes.len() -> u32`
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
    fn definition(&self) -> Definition {
        Definition::CompilerStatic
    }
    fn docs(&self) -> &'static str {
        "Get the length of a string."
    }
}

/// `strcmp(str_addr: (i32,i32), value: str) -> bool`
pub struct StrCmp;
impl Intrinsic for StrCmp {
    fn name(&self) -> &'static str {
        "strcmp"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Global
    }
    fn signature(&self) -> Signature {
        str_helper_sig("value")
    }
    fn definition(&self) -> Definition {
        Definition::CompilerDynamic
    }
    fn docs(&self) -> &'static str {
        "Compare two wasm strings and return whether they are equivalent."
    }
}

/// `strcontains(str_addr: (i32,i32), needle: str) -> bool`
pub struct StrContainsFn;
impl Intrinsic for StrContainsFn {
    fn name(&self) -> &'static str {
        "strcontains"
    }
    fn namespace(&self) -> Namespace {
        Namespace::Global
    }
    fn signature(&self) -> Signature {
        str_helper_sig("needle")
    }
    fn definition(&self) -> Definition {
        Definition::CompilerDynamic
    }
    fn docs(&self) -> &'static str {
        "Check if a wasm string contains another wasm string as a substring (better to use string utility str.contains(str))."
    }
}

fn u32_param(name: &'static str) -> Param {
    Param {
        name,
        ty: ParamTy::Exact(DataType::U32),
    }
}

fn str_helper_sig(arg_name: &'static str) -> Signature {
    Signature {
        params: vec![
            Param {
                name: "str_addr",
                ty: ParamTy::Exact(DataType::Tuple {
                    ty_info: vec![DataType::I32, DataType::I32],
                }),
            },
            Param {
                name: arg_name,
                ty: ParamTy::Exact(DataType::Str),
            },
        ],
        ret: RetTy::Fixed(DataType::Boolean),
        req_args: StackReq::None,
        runnable_in_report_decl_init: true,
    }
}

fn mem_builtin_sig() -> Signature {
    Signature {
        params: vec![u32_param("memid")],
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
