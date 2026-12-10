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
