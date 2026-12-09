use crate::common::error::ErrorGen;
use crate::emitter::memory_allocator::StringAddr;
use crate::generator::folding::stmt::StmtFolder;
use crate::lang_features::libraries::registry::WasmRegistry;
use crate::parser::types::{Block, DataType, Expr, Statement, Value};
use crate::verifier::types::{FoldClass, Record, SymbolTable};
use std::collections::HashMap;
use wirm::Module;

pub fn fold_block<'ir>(
    block: &mut Block,
    as_monitor_module: bool,
    table: &mut SymbolTable,
    registry: &mut WasmRegistry,
    emitted_strings: &HashMap<String, StringAddr>,
    app_wasm: &Module<'ir>,
    err: &mut ErrorGen,
) {
    fold_stmts(
        &mut block.stmts,
        as_monitor_module,
        table,
        registry,
        emitted_strings,
        app_wasm,
        err,
    );
    mark_skippable_resets(block);
}

/// Mark plain (probe-local) var declarations whose per-firing zero-reset can be
/// skipped because the var is provably written before it is ever read.
pub fn mark_skippable_resets(block: &mut Block) {
    let stmts = &mut block.stmts;
    for i in 0..stmts.len() {
        let skip = match &stmts[i] {
            Statement::VarDecl {
                name,
                modifiers,
                ty,
                ..
            } if !modifiers.is_unshared
                && !modifiers.is_frame
                && !matches!(ty, DataType::Map { .. }) =>
            {
                written_before_read(name, &stmts[i + 1..])
            }
            _ => continue,
        };
        if skip {
            if let Statement::VarDecl { modifiers, .. } = &mut stmts[i] {
                modifiers.can_skip_reset = true;
            }
        }
    }
}

fn written_before_read(name: &str, following: &[Statement]) -> bool {
    for stmt in following {
        if let Statement::Assign {
            var_id: Expr::VarId { name: lhs, .. },
            expr,
            ..
        } = stmt
        {
            if lhs == name {
                return !expr_reads_var(expr, name);
            }
        }
        if stmt_reads_var(stmt, name) {
            return false;
        }
    }
    true
}

/// Does `stmt` reference `name` anywhere (as a read or a write target)?
fn stmt_reads_var(stmt: &Statement, name: &str) -> bool {
    match stmt {
        Statement::Assign { var_id, expr, .. } => {
            expr_reads_var(var_id, name) || expr_reads_var(expr, name)
        }
        Statement::Expr { expr, .. } | Statement::Return { expr, .. } => expr_reads_var(expr, name),
        Statement::SetMap { map, key, val, .. } => {
            map == name || expr_reads_var(key, name) || expr_reads_var(val, name)
        }
        Statement::If {
            cond, conseq, alt, ..
        } => {
            expr_reads_var(cond, name)
                || conseq.stmts.iter().any(|s| stmt_reads_var(s, name))
                || alt.stmts.iter().any(|s| stmt_reads_var(s, name))
        }
        Statement::VarDecl { init, .. } => init.as_ref().is_some_and(|e| expr_reads_var(e, name)),
        Statement::Scope { block, .. } => block.stmts.iter().any(|s| stmt_reads_var(s, name)),
        Statement::LibImport { .. } => false,
    }
}

/// Does `expr` read the variable `name`?
fn expr_reads_var(expr: &Expr, name: &str) -> bool {
    match expr {
        Expr::VarId { name: n, .. } => n == name,
        Expr::UnOp { expr, .. } => expr_reads_var(expr, name),
        Expr::BinOp { lhs, rhs, .. } => expr_reads_var(lhs, name) || expr_reads_var(rhs, name),
        Expr::Ternary {
            cond, conseq, alt, ..
        } => {
            expr_reads_var(cond, name) || expr_reads_var(conseq, name) || expr_reads_var(alt, name)
        }
        Expr::Call { args, .. } => args.iter().any(|a| expr_reads_var(a, name)),
        Expr::MapGet { map, key, .. } => map == name || expr_reads_var(key, name),
        Expr::TupleGet { tuple, .. } => expr_reads_var(tuple, name),
        Expr::Primitive { .. } => false,
    }
}

/// Fold expressions within each statement in a slice in-place (1:1 replacement).
/// Unlike `fold_stmts`, this does not handle `If`-branch elimination that could change
/// the number of statements. Use this when the caller holds a `&mut [Statement]`.
pub fn fold_stmts_slice<'ir>(
    stmts: &mut [Statement],
    as_monitor_module: bool,
    table: &mut SymbolTable,
    registry: &mut WasmRegistry,
    emitted_strings: &HashMap<String, StringAddr>,
    app_wasm: &Module<'ir>,
    err: &mut ErrorGen,
) {
    for stmt in stmts.iter_mut() {
        let folded = StmtFolder::fold_stmt(
            stmt,
            as_monitor_module,
            table,
            registry,
            emitted_strings,
            app_wasm,
            err,
        );
        // A folded non-If statement always produces exactly one statement.
        // (If statements are not expected in global_stmts.)
        if let Some(new_stmt) = folded.stmts.into_iter().next() {
            propagate_primitive_assign(&new_stmt, table);
            *stmt = new_stmt;
        }
    }
}

/// Replace each statement with its `StmtFolder`-folded form.
/// `StmtFolder` eliminates dead `If`-branches; all other statements pass through.
pub fn fold_stmts<'ir>(
    stmts: &mut Vec<Statement>,
    as_monitor_module: bool,
    table: &mut SymbolTable,
    registry: &mut WasmRegistry,
    emitted_strings: &HashMap<String, StringAddr>,
    app_wasm: &Module<'ir>,
    err: &mut ErrorGen,
) {
    let original = std::mem::take(stmts);
    for stmt in original {
        let folded = StmtFolder::fold_stmt(
            &stmt,
            as_monitor_module,
            table,
            registry,
            emitted_strings,
            app_wasm,
            err,
        );
        for new_stmt in &folded.stmts {
            propagate_primitive_assign(new_stmt, table);
        }
        stmts.extend(folded.stmts);
    }
}

/// After folding a statement, if it is a primitive assignment
/// (`var = <constant>` or `var x = <constant>`), record the value in the symbol
/// table so that subsequent `fold_var_id` calls inline the constant at every use site.
fn propagate_primitive_assign(stmt: &Statement, table: &mut SymbolTable) {
    let (name, val) = match stmt {
        Statement::Assign {
            var_id: Expr::VarId { name, .. },
            expr: Expr::Primitive { val, .. },
            ..
        } => (name, val),
        Statement::VarDecl {
            name,
            init: Some(Expr::Primitive { val, .. }),
            ..
        } => (name, val),
        _ => return,
    };
    let rec = table.lookup_var_mut(name, false);
    let Some(Record::Var {
        value, fold_class, ..
    }) = rec
    else {
        return;
    };
    // Inline the definition only for vars the classifier deemed foldable: a single
    // constant definition on a plain, non-runtime-backed user var. Tuples are never
    // substituted.
    if matches!(fold_class, FoldClass::Foldable) && !matches!(val, Value::Tuple { .. }) {
        *value = Some(val.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::{mark_skippable_resets, written_before_read};
    use crate::parser::types::{Block, DataType, DeclModifiers, Definition, Expr, Statement};

    fn var(name: &str) -> Expr {
        Expr::VarId {
            definition: Definition::User,
            name: name.to_string(),
            loc: None,
        }
    }

    fn decl(name: &str) -> Statement {
        Statement::VarDecl {
            name: name.to_string(),
            ty: DataType::I32,
            definition: Definition::User,
            modifiers: DeclModifiers::default(),
            init: None,
            loc: None,
        }
    }

    fn assign(name: &str, rhs: Expr) -> Statement {
        Statement::Assign {
            var_id: var(name),
            expr: rhs,
            loc: None,
        }
    }

    fn block(stmts: Vec<Statement>) -> Block {
        Block {
            stmts,
            results: None,
            loc: None,
        }
    }

    #[test]
    fn written_before_read_cases() {
        // First reference is a whole-var assignment whose RHS doesn't read it.
        assert!(written_before_read("a", &[assign("a", var("x"))]));
        // Never referenced again -> its reset would be dead.
        assert!(written_before_read("a", &[assign("x", var("y"))]));
        // Self-referencing assignment reads the var first.
        assert!(!written_before_read("a", &[assign("a", var("a"))]));
        // First reference is a read.
        assert!(!written_before_read(
            "a",
            &[Statement::Expr {
                expr: var("a"),
                loc: None,
            }]
        ));
        // A read in another statement's RHS before the var is assigned.
        assert!(!written_before_read(
            "a",
            &[assign("x", var("a")), assign("a", var("y"))]
        ));
    }

    #[test]
    fn reference_inside_control_flow_keeps_reset() {
        // `a` is only assigned inside a branch; conservatively keep the reset
        // because probe-local vars outlive the enclosing block.
        let if_stmt = Statement::If {
            cond: var("cond"),
            conseq: block(vec![assign("a", var("x"))]),
            alt: block(vec![]),
            loc: None,
        };
        assert!(!written_before_read("a", &[if_stmt]));
    }

    #[test]
    fn mark_sets_flag_only_when_safe() {
        let mut b = block(vec![
            decl("a"),
            assign("a", var("x")),
            decl("b"),
            assign("b", var("b")),
        ]);
        mark_skippable_resets(&mut b);

        let skip = |name: &str| {
            b.stmts.iter().any(|s| {
                matches!(s, Statement::VarDecl { name: n, modifiers, .. }
                    if n == name && modifiers.can_skip_reset)
            })
        };
        assert!(skip("a"), "write-before-read var should skip its reset");
        assert!(!skip("b"), "read-before-write var must keep its reset");
    }
}
