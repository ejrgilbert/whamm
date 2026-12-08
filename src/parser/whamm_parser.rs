use crate::common::error::{ErrorGen, WhammError};
use crate::common::terminal::{long_line, magenta, white};
use crate::parser::generic_constraint::GenericConstraint;
use crate::parser::line_index::LineIndex;
use crate::parser::provider_handler::{get_matches, yml_to_providers, PrintInfo, ProviderDef};
use crate::parser::types;
use crate::parser::types::Statement::LibImport;
use crate::parser::types::{
    print_bound_vars, print_fns, Annotation, BinOp, Block, CallKind, DataType, DeclModifiers,
    Definition, Expr, FnId, Location, NumFmt, NumLit, ProbeRule, Rule, RulePart, Script, Statement,
    UnOp, Value, Whamm, WhammParser, PRATT_PARSER,
};
use pest::error::{Error, LineColLocation};
use pest::iterators::{Pair, Pairs};
use pest::Parser;
use std::process::exit;
use std::str::FromStr;
use termcolor::{BufferWriter, ColorChoice, WriteColor};

const UNEXPECTED_ERR_MSG: &str =
    "WhammParser: Looks like you've found a bug...please report this behavior! Exiting now...";

/// Maximum nesting depth allowed for a single expression
const MAX_NESTING_DEPTH: usize = 48;

pub fn print_info(
    rule: String,
    def_yamls: &[String],
    print_vars: bool,
    print_functions: bool,
    err: &mut ErrorGen,
) -> Result<(), Box<ErrorGen>> {
    let def = yml_to_providers(def_yamls)?;
    assert!(!def.is_empty());
    err.set_script_text(rule.to_owned());
    let line_idx = LineIndex::new(&rule);

    let writer = BufferWriter::stdout(ColorChoice::Always);
    let mut whamm_buffer = writer.buffer();

    // Print `whamm` info
    let mut tabs = 0;
    if print_vars || print_functions {
        white(true, "\nCORE ".to_string(), &mut whamm_buffer);
        magenta(true, "`whamm`".to_string(), &mut whamm_buffer);
        white(true, " FUNCTIONALITY\n\n".to_string(), &mut whamm_buffer);

        // Print the vars
        if print_vars {
            let vars = Whamm::get_bound_vars();
            print_bound_vars(&mut tabs, &vars, &mut whamm_buffer);
        }

        // Print the functions
        if print_functions {
            let functions = Whamm::get_bound_fns();
            print_fns(&mut tabs, &functions, &mut whamm_buffer);
        }
    }

    long_line(&mut whamm_buffer);
    white(true, "\n\n".to_string(), &mut whamm_buffer);

    let mut prov_buff = writer.buffer();
    let mut pkg_buff = writer.buffer();
    let mut evt_buff = writer.buffer();

    let res = WhammParser::parse(Rule::PROBE_RULE, &rule);
    match res {
        Ok(mut pairs) => {
            // Create the probe rule from the input string
            let probe_rule = handle_probe_rule(pairs.next().unwrap(), &line_idx, err);

            // Print the information for the passed probe rule
            let matches = get_matches(&probe_rule, &def, err);
            let mut tabs = 0;
            if !matches.is_empty() {
                probe_rule.print_bold_provider(&mut prov_buff);
                for provider in matches.iter() {
                    provider.print_info(
                        &probe_rule,
                        print_vars,
                        print_functions,
                        &mut prov_buff,
                        &mut pkg_buff,
                        &mut evt_buff,
                        &mut tabs,
                    );
                }
            }
        }
        Err(e) => {
            err.pest_err(e);
        }
    }

    let mut buffs = [whamm_buffer, prov_buff, pkg_buff, evt_buff];

    for buff in buffs.iter_mut() {
        writer
            .print(buff)
            .expect("Uh oh, something went wrong while printing to terminal");
        buff.reset()
            .expect("Uh oh, something went wrong while printing to terminal");
    }
    Ok(())
}

pub fn parse_script(def_yamls: &[String], script: &String, err: &mut ErrorGen) -> Option<Whamm> {
    err.set_script_text(script.to_owned());

    let prov_def = match yml_to_providers(def_yamls) {
        Ok(d) => d,
        Err(mut e) => {
            e.report();
            exit(1);
        }
    };
    assert!(!prov_def.is_empty());

    let line_idx = LineIndex::new(script);

    // Reject pathologically deep bracket nesting up front
    if let Err(offset) = check_source_nesting(script) {
        err.add_error(too_deeply_nested_error(Some(line_idx.pos_of(offset))));
        return None;
    }

    let res = WhammParser::parse(Rule::script, script);
    match res {
        Ok(mut pairs) => {
            let res = to_ast(
                &prov_def,
                &line_idx,
                // inner of script
                pairs.next().unwrap(),
                err,
            );

            match res {
                Ok(ast) => Some(ast),
                Err(e) => {
                    err.pest_err(*e);
                    None
                }
            }
        }
        Err(e) => {
            err.pest_err(e);
            None
        }
    }
}

// ====================
// = AST Constructors =
// ====================

fn to_ast(
    prov_def: &[ProviderDef],
    line_idx: &LineIndex,
    pair: Pair<Rule>,
    err: &mut ErrorGen,
) -> Result<Whamm, Box<Error<Rule>>> {
    // Create initial AST with Whamm node
    let mut whamm = Whamm::new();
    let script_count = 0;

    match pair.as_rule() {
        Rule::script => {
            if let Err(mut e) =
                parser_entry_point(prov_def, line_idx, &mut whamm, script_count, pair, err)
            {
                e.report();
                exit(1);
            }
        }
        rule => {
            err.parse_error(
                Some(UNEXPECTED_ERR_MSG.to_string()),
                Some(line_idx.linecol(pair.as_span())),
                vec![Rule::script],
                vec![rule],
            );
        }
    }

    Ok(whamm)
}

// =======================
// = Pair Handling Logic =
// =======================

fn parser_entry_point(
    prov_def: &[ProviderDef],
    line_idx: &LineIndex,
    whamm: &mut Whamm,
    script_count: usize,
    pair: Pair<Rule>,
    err: &mut ErrorGen,
) -> Result<(), Box<ErrorGen>> {
    match pair.as_rule() {
        Rule::script => {
            handle_script(prov_def, line_idx, whamm, pair, err)?;
        }
        Rule::lib_import => handle_lib_import(line_idx, whamm, script_count, pair),
        Rule::if_stmt => {
            handle_global_if_stmt(line_idx, whamm, script_count, pair, err);
        }
        Rule::statement => {
            handle_global_statements(line_idx, whamm, script_count, pair, err);
        }
        Rule::probe_def => {
            handle_probe_def(line_idx, whamm, prov_def, script_count, pair, err);
        }
        Rule::EOI => {}
        Rule::fn_def => {
            handle_fn_def(line_idx, whamm, script_count, pair, err);
        }
        rule => {
            err.parse_error(
                None,
                Some(line_idx.linecol(pair.as_span())),
                vec![
                    Rule::script,
                    Rule::statement,
                    Rule::probe_def,
                    Rule::EOI,
                    Rule::fn_def,
                ],
                vec![rule],
            );
        }
    }
    Ok(())
}

pub fn handle_script(
    prov_def: &[ProviderDef],
    line_idx: &LineIndex,
    whamm: &mut Whamm,
    pair: Pair<Rule>,
    err: &mut ErrorGen,
) -> Result<(), Box<ErrorGen>> {
    let base_script = Script::new();
    let new_script_count = whamm.add_script(base_script);

    for p in pair.into_inner() {
        parser_entry_point(prov_def, line_idx, whamm, new_script_count, p, err)?;
    }
    Ok(())
}

pub fn handle_lib_import(
    line_idx: &LineIndex,
    whamm: &mut Whamm,
    script_count: usize,
    pair: Pair<Rule>,
) {
    // Add lib import to the script
    let script: &mut Script = whamm.scripts.get_mut(script_count).unwrap();

    let lib_name: Pair<Rule> = pair.into_inner().next().unwrap();
    let lib_import = LibImport {
        lib_name: lib_name.as_str().parse().unwrap(),
        loc: Some(Location {
            line_col: line_idx.linecol(lib_name.as_span()),
            path: None,
        }),
    };

    script.add_global_stmts(vec![lib_import]);
}

pub fn handle_global_if_stmt(
    line_idx: &LineIndex,
    whamm: &mut Whamm,
    script_count: usize,
    pair: Pair<Rule>,
    err: &mut ErrorGen,
) {
    // Add global if stmt to the script
    let script: &mut Script = whamm.scripts.get_mut(script_count).unwrap();
    script.add_global_stmts(handle_if(pair, line_idx, err));
}

pub fn handle_global_statements(
    line_idx: &LineIndex,
    whamm: &mut Whamm,
    script_count: usize,
    pair: Pair<Rule>,
    err: &mut ErrorGen,
) {
    // Add global statements to the script
    let script: &mut Script = whamm.scripts.get_mut(script_count).unwrap();
    script.add_global_stmts(handle_stmts(&mut pair.into_inner(), line_idx, err));
}

pub fn handle_probe_def(
    line_idx: &LineIndex,
    whamm: &mut Whamm,
    prov_def: &[ProviderDef],
    script_count: usize,
    pair: Pair<Rule>,
    err: &mut ErrorGen,
) {
    let mut pair = pair.into_inner();
    let rule_rule = pair.next().unwrap();
    // Get out the rule info
    let probe_rule = handle_probe_rule(rule_rule, line_idx, err);

    // Get out the probe predicate/body contents
    let next = pair.next();
    let (this_predicate, this_body) = match next {
        Some(mut n) => {
            let this_predicate = if matches!(n.as_rule(), Rule::predicate) {
                let res = match handle_expr(n.into_inner().next().unwrap(), line_idx) {
                    Ok(res) => Some(res),
                    Err(errors) => {
                        let _ = err.add_errors(errors);
                        // ignore predicate due to errors
                        None
                    }
                };
                n = pair.next().unwrap();
                res
            } else {
                None
            };

            let this_body = if matches!(n.as_rule(), Rule::block) {
                let loc = line_idx.linecol(n.as_span());
                let block = handle_body(&mut n.into_inner(), loc, line_idx, err);
                if block.is_empty() {
                    None
                } else {
                    Some(block)
                }
            } else {
                None
            };

            (this_predicate, this_body)
        }
        None => (None, None),
    };

    // Add probe definition to the script
    let script: &mut Script = whamm.scripts.get_mut(script_count).unwrap();
    script.add_probe(&probe_rule, prov_def, this_predicate, this_body, err);
}

pub fn handle_fn_def(
    line_idx: &LineIndex,
    whamm: &mut Whamm,
    script_count: usize,
    pair: Pair<Rule>,
    err: &mut ErrorGen,
) {
    let mut pairs = pair.into_inner();

    // Get the function name
    let fn_name: Pair<Rule> = pairs.next().unwrap();
    let fn_id = FnId {
        name: fn_name.as_str().parse().unwrap(),
        loc: Some(Location {
            line_col: line_idx.linecol(fn_name.as_span()),
            path: None,
        }),
    };

    // Get the parameters
    let mut params = vec![];
    let mut next = pairs.next();
    while let Some(n) = &next {
        if matches!(n.as_rule(), Rule::param) {
            if let Some(param) =
                handle_param(n.clone().into_inner(), line_idx, Definition::User, err)
            {
                params.push(param)
            }
            next = pairs.next();
        } else {
            break;
        }
    }

    // Get the return type
    let return_ty = match next.clone() {
        Some(pair) => {
            if !matches!(pair.as_rule(), Rule::block) {
                next = pairs.next();
                type_from_rule_handler(pair, line_idx, err)
            } else {
                DataType::empty_tuple()
            }
        }
        None => DataType::empty_tuple(),
    };

    // Get the function body
    let body = if let Some(n) = next {
        if matches!(n.as_rule(), Rule::block) {
            let loc = line_idx.linecol(n.as_span());
            let mut pairs = n.into_inner();
            handle_body(&mut pairs, loc, line_idx, err)
        } else {
            // If didn't match, create empty body
            Block::default()
        }
    } else {
        // If didn't match, create empty body
        Block::default()
    };

    // Add the new function to the current script
    let script: &mut Script = whamm.scripts.get_mut(script_count).unwrap();
    script.fns.push(types::Fn {
        runnable_in_report_decl_init: true,
        def: Definition::User,
        name: fn_id,
        params,
        body,
        results: return_ty,
        scope_id: 0,
    });
}

fn handle_probe_rule(pair: Pair<Rule>, line_idx: &LineIndex, err: &mut ErrorGen) -> ProbeRule {
    match pair.as_rule() {
        Rule::PROBE_RULE => probe_rule_from_rule(pair, line_idx, err),
        rule => {
            err.parse_error(
                Some(UNEXPECTED_ERR_MSG.to_string()),
                Some(line_idx.linecol(pair.as_span())),
                vec![Rule::PROBE_RULE],
                vec![rule],
            );
            ProbeRule::default()
        }
    }
}

pub fn expr_from_pair(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    match pair.as_rule() {
        Rule::assignment_rhs => expr_from_pair(pair.into_inner().next().unwrap(), line_idx),
        Rule::ternary => handle_ternary(pair, line_idx),
        Rule::arg => handle_arg(pair, line_idx),
        Rule::expr => handle_expr(pair, line_idx),
        rule => Err(vec![ErrorGen::get_parse_error(
            None,
            Some(line_idx.linecol(pair.as_span())),
            vec![Rule::expr, Rule::arg, Rule::ternary],
            vec![rule],
        )]),
    }
}

// ====================
// = HELPER FUNCTIONS =
// ====================

// STATEMENTS

fn handle_body(
    pairs: &mut Pairs<Rule>,
    line_col: LineColLocation,
    line_idx: &LineIndex,
    err: &mut ErrorGen,
) -> Block {
    let mut stmts = vec![];
    for pair in pairs {
        let new_stmts = if matches!(pair.as_rule(), Rule::if_stmt) {
            handle_if(pair, line_idx, err)
        } else if matches!(pair.as_rule(), Rule::statement) {
            handle_stmts(&mut pair.into_inner(), line_idx, err)
        } else {
            break;
        };
        stmts.extend(new_stmts);
    }
    Block {
        stmts,
        results: None,
        loc: Some(Location {
            line_col,
            path: None,
        }),
    }
}

fn handle_stmts(
    pairs: &mut Pairs<Rule>,
    line_idx: &LineIndex,
    err: &mut ErrorGen,
) -> Vec<Statement> {
    let mut stmts = vec![];
    pairs.for_each(|p| {
        for stmt in stmt_from_rule(p, line_idx, err) {
            stmts.push(stmt);
        }
    });
    stmts
}

fn stmt_from_rule(pair: Pair<Rule>, line_idx: &LineIndex, err: &mut ErrorGen) -> Vec<Statement> {
    match pair.as_rule() {
        Rule::statement => {
            let stmt = pair.into_inner().next().unwrap();
            stmt_from_rule(stmt, line_idx, err)
        }
        Rule::decl => handle_decl(&mut pair.into_inner(), line_idx, err),
        Rule::assignment => handle_assignment(pair, line_idx, err),
        Rule::lib_call => handle_lib_call_outer(pair, line_idx, err),
        Rule::fn_call => handle_function_call_outer(pair, line_idx, err),
        Rule::incrementor => handle_incrementor(pair, line_idx, err),
        Rule::decrementor => handle_decrementor(pair, line_idx, err),
        Rule::ret => handle_ret(pair, line_idx, err),
        Rule::decl_init => handle_decl_init(pair, line_idx, err),
        Rule::if_stmt => handle_if(pair, line_idx, err),
        Rule::special_decl => handle_special_decl(pair, line_idx, err),
        rule => {
            err.parse_error(
                None,
                Some(line_idx.linecol(pair.as_span())),
                vec![
                    Rule::statement,
                    Rule::decl,
                    Rule::assignment,
                    Rule::lib_call,
                    Rule::fn_call,
                    Rule::incrementor,
                    Rule::decrementor,
                    Rule::ret,
                    Rule::decl_init,
                    Rule::special_decl,
                ],
                vec![rule],
            );
            vec![]
        }
    }
}

fn handle_decl(pair: &mut Pairs<Rule>, line_idx: &LineIndex, err: &mut ErrorGen) -> Vec<Statement> {
    let var_id_rule = pair.next().unwrap();
    let var_id_line_col = line_idx.linecol(var_id_rule.as_span());

    let type_rule = pair.next().unwrap();
    let type_line_col = line_idx.linecol(type_rule.as_span());
    let ty = type_from_rule_handler(type_rule, line_idx, err);

    let name = var_id_rule.as_str().to_string();
    vec![Statement::VarDecl {
        name,
        ty,
        definition: Definition::User,
        modifiers: DeclModifiers::default(),
        init: None,
        loc: Some(Location::from(&var_id_line_col, &type_line_col, None)),
    }]
}

fn handle_assignment(pair: Pair<Rule>, line_idx: &LineIndex, err: &mut ErrorGen) -> Vec<Statement> {
    let mut pairs = pair.into_inner();

    // get the target assignee
    let var_id_rule = pairs.next().unwrap();
    let var_id_line_col = line_idx.linecol(var_id_rule.as_span());
    let (var_id, key, is_map) = handle_lhs(var_id_rule, line_idx, err);

    // get the value to assign
    let val_rule = pairs.next().unwrap();
    let val_line_col = line_idx.linecol(val_rule.as_span());
    let val = match expr_primary(val_rule, line_idx) {
        Ok(expr) => expr,
        Err(errors) => {
            let _ = err.add_errors(errors);
            return vec![];
        }
    };

    // create the assignment statement
    if is_map {
        let Expr::VarId { name: map_name, .. } = var_id else {
            unreachable!("map assignment target should be VarId");
        };
        vec![Statement::SetMap {
            map: map_name,
            key: key.unwrap(),
            val,
            loc: Some(Location::from(&var_id_line_col, &val_line_col, None)),
        }]
    } else {
        vec![Statement::Assign {
            var_id,
            expr: val,
            loc: Some(Location::from(&var_id_line_col, &val_line_col, None)),
        }]
    }
}

fn handle_lib_call_outer(
    pair: Pair<Rule>,
    line_idx: &LineIndex,
    err: &mut ErrorGen,
) -> Vec<Statement> {
    match handle_lib_call(pair, line_idx) {
        Ok(call) => {
            let call_loc = call.loc().clone();
            vec![Statement::Expr {
                expr: call,
                loc: call_loc,
            }]
        }
        Err(errors) => {
            let _ = err.add_errors(errors);
            vec![]
        }
    }
}
fn handle_function_call_outer(
    pair: Pair<Rule>,
    line_idx: &LineIndex,
    err: &mut ErrorGen,
) -> Vec<Statement> {
    match handle_fn_call(pair, line_idx) {
        Ok(call) => {
            let call_loc = call.loc().clone();
            vec![Statement::Expr {
                expr: call,
                loc: call_loc,
            }]
        }
        Err(errors) => {
            let _ = err.add_errors(errors);
            vec![]
        }
    }
}
fn handle_incrementor(
    pair: Pair<Rule>,
    line_idx: &LineIndex,
    err: &mut ErrorGen,
) -> Vec<Statement> {
    vec![handle_custom_binop(
        BinOp::Add,
        Expr::one(line_idx.linecol(pair.as_span())),
        pair,
        line_idx,
        err,
    )]
}

fn handle_decrementor(
    pair: Pair<Rule>,
    line_idx: &LineIndex,
    err: &mut ErrorGen,
) -> Vec<Statement> {
    vec![handle_custom_binop(
        BinOp::Subtract,
        Expr::one(line_idx.linecol(pair.as_span())),
        pair,
        line_idx,
        err,
    )]
}

fn handle_lhs(
    pair: Pair<Rule>,
    line_idx: &LineIndex,
    err: &mut ErrorGen,
) -> (Expr, Option<Expr>, bool) {
    match expr_primary(pair, line_idx) {
        Ok(expr) => match expr {
            Expr::MapGet { map, key, loc } => (
                Expr::VarId {
                    definition: Definition::User,
                    name: map,
                    loc,
                },
                Some(*key),
                true,
            ),
            var_id => (var_id, None, false),
        },
        Err(errors) => {
            let _ = err.add_errors(errors);
            (
                Expr::VarId {
                    definition: Definition::User,
                    name: "placeholder".to_string(),
                    loc: None,
                },
                None,
                false,
            )
        }
    }
}

fn handle_custom_binop(
    op: BinOp,
    rhs: Expr,
    pair: Pair<Rule>,
    line_idx: &LineIndex,
    err: &mut ErrorGen,
) -> Statement {
    let full_loc = line_idx.linecol(pair.as_span());
    let mut pair = pair.into_inner();
    let var_id_rule = pair.next().unwrap();
    // get the increment target
    let (var_id, target_key, is_map) = handle_lhs(var_id_rule, line_idx, err);

    let binop_lhs = if is_map {
        let Expr::VarId {
            ref name, ref loc, ..
        } = var_id
        else {
            unreachable!("map assignment target should be VarId");
        };
        Expr::MapGet {
            map: name.clone(),
            key: Box::new(target_key.clone().unwrap()),
            loc: loc.clone(),
        }
    } else {
        var_id.clone()
    };

    let val = Expr::BinOp {
        lhs: Box::new(binop_lhs),
        op,
        rhs: Box::new(rhs),

        done_on: None,
        loc: Some(Location {
            line_col: full_loc.clone(),
            path: None,
        }),
    };

    if is_map {
        let Expr::VarId { name: map_name, .. } = var_id else {
            unreachable!("map assignment target should be VarId");
        };
        Statement::SetMap {
            map: map_name,
            key: target_key.unwrap(),
            val,
            loc: Some(Location {
                line_col: full_loc,
                path: None,
            }),
        }
    } else {
        Statement::Assign {
            var_id,
            expr: val,
            loc: Some(Location {
                line_col: full_loc,
                path: None,
            }),
        }
    }
}

fn handle_ret(pair: Pair<Rule>, line_idx: &LineIndex, err: &mut ErrorGen) -> Vec<Statement> {
    let ret_statement_line_col: LineColLocation = line_idx.linecol(pair.as_span());

    match pair.into_inner().next() {
        None => {
            vec![Statement::Return {
                expr: Expr::Primitive {
                    val: Value::Tuple {
                        ty: DataType::empty_tuple(),
                        vals: vec![],
                    },
                    loc: Some(Location {
                        line_col: ret_statement_line_col.clone(),
                        path: None,
                    }),
                },
                loc: Some(Location {
                    line_col: ret_statement_line_col.clone(),
                    path: None,
                }),
            }]
        }
        Some(val) => match expr_from_pair(val, line_idx) {
            Err(errors) => {
                let _ = err.add_errors(errors);
                vec![]
            }
            Ok(expr) => {
                vec![Statement::Return {
                    expr,
                    loc: Some(Location {
                        line_col: ret_statement_line_col.clone(),
                        path: None,
                    }),
                }]
            }
        },
    }
}

fn handle_decl_init(pair: Pair<Rule>, line_idx: &LineIndex, err: &mut ErrorGen) -> Vec<Statement> {
    let pair_loc = pair.as_span();
    let mut pairs = pair.into_inner();

    // create the decl
    let decl_pair = pairs.next().unwrap();
    let decls = match decl_pair.as_rule() {
        Rule::special_decl => handle_special_decl(decl_pair, line_idx, err),
        Rule::decl => handle_decl(&mut decl_pair.into_inner(), line_idx, err),
        rule => {
            err.parse_error(
                Some(UNEXPECTED_ERR_MSG.to_string()),
                Some(line_idx.linecol(pair_loc)),
                vec![Rule::special_decl, Rule::decl],
                vec![rule],
            );
            vec![]
        }
    };
    let decl = decls.first().unwrap();

    // get the assignment
    let expr_rule = pairs.next().unwrap();
    let expr_line_col = line_idx.linecol(expr_rule.as_span());
    match expr_from_pair(expr_rule, line_idx) {
        Ok(expr) => {
            let loc = decl
                .line_col()
                .map(|loc| Location::from(&loc.clone(), &expr_line_col, None));

            match decl {
                Statement::VarDecl {
                    name,
                    definition,
                    modifiers,
                    ..
                } => {
                    // A variable cannot self-reference in its own initializer
                    if expr.references_var(name) {
                        err.type_check_error(
                            format!("`{name}` cannot be used in its own initializer"),
                            &Some(expr_line_col.clone()),
                        );
                        return vec![];
                    }
                    if modifiers.is_unshared || modifiers.is_report {
                        // These vars keep their init on the decl so the verifier
                        // can enforce that it does not read probe-local state
                        let mut d = decl.to_owned();
                        if let Statement::VarDecl { init, .. } = &mut d {
                            *init = Some(expr);
                        }
                        vec![d]
                    } else {
                        // Former plain Decl: emit decl + separate Assign
                        vec![
                            decl.to_owned(),
                            Statement::Assign {
                                var_id: Expr::VarId {
                                    definition: *definition,
                                    name: name.clone(),
                                    loc: None,
                                },
                                expr,
                                loc,
                            },
                        ]
                    }
                }
                _ => vec![],
            }
        }
        Err(errors) => {
            let _ = err.add_errors(errors);
            vec![]
        }
    }
}
fn handle_if(pair: Pair<Rule>, line_idx: &LineIndex, err: &mut ErrorGen) -> Vec<Statement> {
    let if_stmt_line_col: LineColLocation = line_idx.linecol(pair.as_span());
    let mut pairs = pair.into_inner();

    // get the conditional
    let cond = match expr_from_pair(pairs.next().unwrap(), line_idx) {
        Ok(expr) => expr,
        Err(errors) => {
            let _ = err.add_errors(errors);
            return vec![];
        }
    };

    // get the consequent block
    let conseq_pair = pairs.next().unwrap();
    let line_col = line_idx.linecol(conseq_pair.as_span());
    let conseq = handle_body(&mut conseq_pair.into_inner(), line_col, line_idx, err);

    // get the alternate block
    match pairs.next() {
        Some(inner) => {
            let alt = handle_alt(inner, line_idx, err);
            vec![Statement::If {
                cond,
                conseq,
                alt,
                loc: Some(Location {
                    line_col: if_stmt_line_col.clone(),
                    path: None,
                }),
            }]
        }
        None => {
            vec![Statement::If {
                cond,
                conseq,
                alt: Block {
                    stmts: vec![],
                    results: None,
                    loc: Some(Location {
                        line_col: if_stmt_line_col.clone(),
                        path: None,
                    }),
                },
                loc: Some(Location {
                    line_col: if_stmt_line_col.clone(),
                    path: None,
                }),
            }]
        }
    }
}

fn handle_alt(pair: Pair<Rule>, line_idx: &LineIndex, err: &mut ErrorGen) -> Block {
    let alt_loc = line_idx.linecol(pair.as_span());
    match pair.as_rule() {
        Rule::else_stmt => handle_else(pair, line_idx, err),
        Rule::elif => handle_elif(pair, line_idx, err),
        _ => {
            err.parse_error(
                Some("Error parsing if/else".to_string()),
                Some(alt_loc.clone()),
                vec![Rule::else_stmt, Rule::elif],
                vec![pair.as_rule()],
            );
            Block::default()
        }
    }
}

fn handle_else(pair: Pair<Rule>, line_idx: &LineIndex, err: &mut ErrorGen) -> Block {
    let line_col = line_idx.linecol(pair.as_span());
    let mut pairs = pair.into_inner();

    let block = pairs.next().unwrap();
    handle_body(&mut block.into_inner(), line_col, line_idx, err)
}

fn handle_elif(pair: Pair<Rule>, line_idx: &LineIndex, err: &mut ErrorGen) -> Block {
    let alt_loc = line_idx.linecol(pair.as_span());

    // get the condition
    let mut pairs = pair.into_inner();
    let cond = match expr_from_pair(pairs.next().unwrap(), line_idx) {
        Ok(expr) => expr,
        Err(errors) => {
            let _ = err.add_errors(errors);
            return Block::default();
        }
    };

    // get the consequent
    let inner_block_pair = pairs.next().unwrap();
    let inner_block_loc = line_idx.linecol(inner_block_pair.as_span());
    let inner_block = handle_body(
        &mut inner_block_pair.into_inner(),
        inner_block_loc,
        line_idx,
        err,
    );

    let next_pair = pairs.next();
    if next_pair.is_none() {
        // no more elifs, return
        return Block {
            stmts: vec![Statement::If {
                cond,
                conseq: inner_block,
                alt: Block {
                    stmts: vec![],
                    results: None,
                    loc: Some(Location {
                        line_col: alt_loc.clone(),
                        path: None,
                    }),
                },
                loc: Some(Location {
                    line_col: alt_loc.clone(),
                    path: None,
                }),
            }],
            results: None,
            loc: Some(Location {
                line_col: alt_loc.clone(),
                path: None,
            }),
        };
    }

    // keep going
    let alt = handle_alt(next_pair.unwrap(), line_idx, err);
    Block {
        stmts: vec![Statement::If {
            cond,
            conseq: inner_block,
            alt,
            loc: Some(Location {
                line_col: alt_loc.clone(),
                path: None,
            }),
        }],
        results: None,
        loc: Some(Location {
            line_col: alt_loc.clone(),
            path: None,
        }),
    }
}

fn handle_special_decl(
    pair: Pair<Rule>,
    line_idx: &LineIndex,
    err: &mut ErrorGen,
) -> Vec<Statement> {
    let line_col = line_idx.linecol(pair.as_span());
    let mut pairs = pair.into_inner();

    // handle var_decorator(s)
    let mut is_report = false;
    let mut is_unshared = false;
    let mut is_frame = false;
    let decorator_pairs = pairs.next().unwrap().into_inner();
    for pair in decorator_pairs {
        match pair.as_rule() {
            Rule::FRAME => {
                if is_frame {
                    // cannot mark as frame 2x, error
                    err.parse_error(
                        Some(
                            "Marked variable with 'frame' multiple times, should only mark once."
                                .to_string(),
                        ),
                        Some(line_idx.linecol(pair.as_span())),
                        vec![],
                        vec![],
                    )
                }
                is_frame = true
            }
            Rule::REPORT => {
                if is_report {
                    // cannot mark as report 2x, error
                    err.parse_error(
                        Some(
                            "Marked variable with 'report' multiple times, should only mark once."
                                .to_string(),
                        ),
                        Some(line_idx.linecol(pair.as_span())),
                        vec![],
                        vec![],
                    )
                }
                is_report = true
            }
            Rule::UNSHARED => {
                if is_unshared {
                    // cannot mark as unshared 2x, error
                    err.parse_error(
                        Some(
                            "Marked variable with 'unshared' multiple times, should only mark once."
                                .to_string(),
                        ),
                        Some(line_idx.linecol(pair.as_span())),
                        vec![],
                        vec![],
                    )
                }
                is_unshared = true
            }
            rule => {
                err.parse_error(
                    Some(UNEXPECTED_ERR_MSG.to_string()),
                    Some(line_idx.linecol(pair.as_span())),
                    vec![Rule::REPORT, Rule::UNSHARED, Rule::FRAME],
                    vec![rule],
                );
            }
        }
    }

    // `frame` is a distinct storage class (a per-invocation local) and cannot be
    // combined with the memory-backed `report`/`unshared` decorators.
    if is_frame && (is_report || is_unshared) {
        err.parse_error(
            Some(
                "'frame' cannot be combined with 'report' or 'unshared' (different storage)."
                    .to_string(),
            ),
            Some(line_col.clone()),
            vec![],
            vec![],
        );
    }

    // next should be the declaration
    let decl = stmt_from_rule(pairs.next().unwrap(), line_idx, err);
    // The inner decl is always a VarDecl; promote it to the decorated storage class.
    let mut d = decl.first().unwrap().to_owned();
    if let Statement::VarDecl { modifiers, loc, .. } = &mut d {
        *modifiers = if is_frame {
            DeclModifiers::frame()
        } else {
            DeclModifiers::unshared(is_report)
        };
        *loc = Some(Location {
            line_col,
            path: None,
        });
    }
    vec![d]
}
// EXPRESSIONS

/// Parse a `GENERIC_HEADER`'s inner `typeparam_decl`s into `(name, constraint)` pairs.
fn handle_generic_header(
    decls: Pairs<Rule>,
    line_idx: &LineIndex,
    err: &mut ErrorGen,
) -> Vec<(String, GenericConstraint)> {
    let mut type_params = vec![];
    for decl in decls {
        if !matches!(decl.as_rule(), Rule::typeparam_decl) {
            continue;
        }
        let mut inner = decl.into_inner();
        let name = inner.next().unwrap().as_str().to_string();
        let constraint = match inner.next() {
            Some(class) => match class.as_str().parse::<GenericConstraint>() {
                Ok(constraint) => constraint,
                Err(msg) => {
                    err.parse_error(
                        Some(msg),
                        Some(line_idx.linecol(class.as_span())),
                        vec![],
                        vec![],
                    );
                    GenericConstraint::Top
                }
            },
            None => GenericConstraint::Top,
        };
        type_params.push((name, constraint));
    }
    type_params
}

pub fn handle_param(
    mut pairs: Pairs<Rule>,
    line_idx: &LineIndex,
    definition: Definition,
    err: &mut ErrorGen,
) -> Option<(Expr, DataType)> {
    if let Some(id_rule) = pairs.next() {
        // process the name
        let id = handle_id(id_rule, line_idx, definition);
        // process the type
        let ty = type_from_rule_handler(pairs.next().unwrap(), line_idx, err);
        Some((id, ty))
    } else {
        None
    }
}

fn handle_lib_call(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    let loc = line_idx.linecol(pair.as_span());
    let mut pairs = pair.into_inner();

    // check if we have an annotation on this library call
    let s = pairs.next().unwrap();
    let (annotation, lib_name) = if s.as_str().starts_with("@") {
        let annotation = handle_annotation(s, line_idx)?;
        let lib_name_rule = pairs.next().unwrap();
        (Some(annotation), lib_name_rule.as_str().to_string())
    } else {
        (None, s.as_str().to_string())
    };

    // Build the inner Call with the obj-receiver/annotation lifted onto its
    // CallKind::Pending, so the verifier resolves it directly without needing
    // an ambient stack. The wrapping ObjCall is no longer part of the AST.
    let lib_func_call = handle_fn_call(pairs.next().unwrap(), line_idx)?;
    let Expr::Call {
        fn_target,
        args,
        loc: inner_loc,
        ..
    } = lib_func_call
    else {
        unreachable!("handle_fn_call always returns Expr::Call");
    };
    let outer_loc = Some(Location {
        line_col: loc,
        path: None,
    });
    Ok(Expr::Call {
        fn_target,
        args,
        kind: CallKind::Pending {
            obj_receiver: Some(lib_name),
            annotation,
        },
        // Prefer the outer span (covers `obj.method(...)`) for diagnostics;
        // fall back to the inner span if construction is odd.
        loc: outer_loc.or(inner_loc),
    })
}

fn handle_annotation(
    pair: Pair<Rule>,
    line_idx: &LineIndex,
) -> Result<Annotation, Vec<WhammError>> {
    let mut pairs = pair.into_inner();
    let annotation_pair = pairs.next().unwrap();
    let annotation_string = annotation_pair.as_str();

    Annotation::try_from(annotation_string).map_err(|err| {
        vec![ErrorGen::get_parse_error(
            Some(err),
            Some(line_idx.linecol(annotation_pair.as_span())),
            vec![],
            vec![],
        )]
    })
}

fn handle_fn_call(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    // This has to be duplicated due to the Expression/Statement masking as the function return type
    let mut pairs = pair.into_inner();

    let fn_rule = pairs.next().unwrap();
    let fn_target_line_col = line_idx.linecol(fn_rule.as_span());
    let fn_target = handle_id(fn_rule, line_idx, Definition::User);

    // handle args
    let mut args = vec![];
    let mut errors = vec![];
    for next in pairs {
        match handle_arg(next, line_idx) {
            Ok(expr) => {
                args.push(expr);
            }
            Err(err) => {
                errors.extend(err);
            }
        };
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    let last_arg_loc = if let Some(last_arg) = args.last() {
        last_arg
            .loc()
            .as_ref()
            .map(|last_arg_loc| last_arg_loc.line_col.clone())
    } else {
        None
    };

    if let Some(last_arg_loc) = last_arg_loc {
        Ok(Expr::Call {
            fn_target: Box::new(fn_target),
            args,
            kind: CallKind::pending(),
            loc: Some(Location::from(&fn_target_line_col, &last_arg_loc, None)),
        })
    } else {
        Ok(Expr::Call {
            fn_target: Box::new(fn_target),
            args,
            kind: CallKind::pending(),
            loc: Some(Location {
                line_col: fn_target_line_col.clone(),
                path: None,
            }),
        })
    }
}

fn handle_ternary(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    let pair_loc = line_idx.linecol(pair.as_span());
    let mut pairs = pair.into_inner();

    let cond_rule = pairs.next().unwrap();
    let cond = match expr_from_pair(cond_rule, line_idx) {
        Ok(expr) => expr,
        other => {
            return other;
        }
    };

    let conseq_rule = pairs.next().unwrap();
    let conseq = match expr_from_pair(conseq_rule, line_idx) {
        Ok(expr) => expr,
        other => {
            return other;
        }
    };

    let alt_rule = pairs.next().unwrap();
    let alt = match expr_from_pair(alt_rule, line_idx) {
        Ok(expr) => expr,
        other => {
            return other;
        }
    };

    Ok(Expr::Ternary {
        cond: Box::new(cond),
        conseq: Box::new(conseq),
        alt: Box::new(alt),
        ty: None,
        loc: Some(Location {
            line_col: pair_loc,
            path: None,
        }),
    })
}

fn handle_arg(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    let mut pairs = pair.into_inner();
    let arg = pairs.next().unwrap();
    match arg.as_rule() {
        Rule::expr => handle_expr(arg, line_idx),
        _ => expr_primary(arg, line_idx),
    }
}

/// TLDR; We cannot keep from passing up WhammErrors during parsing.
///
/// NOTE -- I've tried to refactor to push down using the ErrorGen into the PRATT_PARSER
/// logic, but it's not possible due to the following compilation error:
/// error[E0499]: cannot borrow `***err` as mutable more than once at a time
///    --> src/parser/whamm_parser.rs:904:20
///     |
/// 874 |         .map_primary(|primary| -> Expr { expr_primary(primary, err) })
///     |                      -----------------                         --- first borrow occurs due to use of `*err` in closure
///     |                      |
///     |                      first mutable borrow occurs here
/// ...
/// 904 |         .map_infix(|lhs, op, rhs| -> Expr {
///     |          --------- ^^^^^^^^^^^^^^^^^^^^^^ second mutable borrow occurs here
///     |          |
///     |          first borrow later used by call
/// ...
/// 927 |                     err.parse_error(
///     |                     --- second borrow occurs due to use of `***err` in closure
///
/// Since there are multiple live mutable references to the ErrorGen, it won't compile.
/// I think this would be a problem even if we were to refactor the Parser into an object that
/// would hold the mutable reference to the error gen as a member field. This is because you'd call
/// self.<something> which would require 2 mutable references to self between the closures.
pub fn handle_expr(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    let pairs = pair.into_inner();
    let expr = PRATT_PARSER
        .map_primary(|primary| -> Result<Expr, Vec<WhammError>> { expr_primary(primary, line_idx) })
        .map_prefix(|op, rhs| -> Result<Expr, Vec<WhammError>> {
            match rhs {
                Ok(rhs) => {
                    let op = match op.as_rule() {
                        Rule::neg => UnOp::Not,
                        Rule::binary_not => UnOp::BitwiseNot,
                        rule => {
                            return Err(vec![ErrorGen::get_parse_error(
                                Some(UNEXPECTED_ERR_MSG.to_string()),
                                Some(line_idx.linecol(op.as_span())),
                                vec![Rule::neg],
                                vec![rule],
                            )]);
                        }
                    };
                    let loc = rhs.loc().clone();

                    Ok(Expr::UnOp {
                        op,
                        expr: Box::new(rhs),
                        done_on: None,
                        loc,
                    })
                }
                Err(errors) => Err(errors),
            }
        })
        .map_infix(|lhs, op, rhs| -> Result<Expr, Vec<WhammError>> {
            match (lhs, rhs) {
                (Ok(lhs), Ok(rhs)) => {
                    let op = match op.as_rule() {
                        // Logical operators
                        Rule::and => BinOp::And,
                        Rule::or => BinOp::Or,

                        // Relational operators
                        Rule::eq => BinOp::EQ,
                        Rule::ne => BinOp::NE,
                        Rule::ge => BinOp::GE,
                        Rule::gt => BinOp::GT,
                        Rule::le => BinOp::LE,
                        Rule::lt => BinOp::LT,

                        // Highest precedence arithmetic operators
                        Rule::add => BinOp::Add,
                        Rule::subtract => BinOp::Subtract,

                        // Next highest precedence arithmetic operators
                        Rule::multiply => BinOp::Multiply,
                        Rule::divide => BinOp::Divide,
                        Rule::modulo => BinOp::Modulo,

                        // Bitwise Operators
                        Rule::lshift => BinOp::LShift,
                        Rule::rshift => BinOp::RShift,
                        Rule::binary_and => BinOp::BitAnd,
                        Rule::binary_or => BinOp::BitOr,
                        Rule::binary_xor => BinOp::BitXor,

                        rule => {
                            return Err(vec![ErrorGen::get_parse_error(
                                None,
                                Some(line_idx.linecol(op.as_span())),
                                vec![
                                    Rule::and,
                                    Rule::or,
                                    Rule::eq,
                                    Rule::ne,
                                    Rule::ge,
                                    Rule::gt,
                                    Rule::le,
                                    Rule::lt,
                                    Rule::add,
                                    Rule::subtract,
                                    Rule::multiply,
                                    Rule::divide,
                                    Rule::modulo,
                                    Rule::lshift,
                                    Rule::rshift,
                                    Rule::binary_and,
                                    Rule::binary_or,
                                    Rule::binary_xor,
                                ],
                                vec![rule],
                            )]);
                        }
                    };

                    let loc = if let (Some(lhs_loc), Some(rhs_loc)) = (lhs.loc(), rhs.loc()) {
                        let lhs_line_col = lhs_loc.line_col.clone();
                        let rhs_line_col = rhs_loc.line_col.clone();
                        Some(Location::from(&lhs_line_col, &rhs_line_col, None))
                    } else {
                        None
                    };

                    Ok(Expr::BinOp {
                        lhs: Box::new(lhs),
                        op,
                        rhs: Box::new(rhs),
                        done_on: None,
                        loc,
                    })
                }
                (lhs, rhs) => {
                    let mut errors = vec![];
                    if let Err(lhs_err) = lhs {
                        errors.extend(lhs_err);
                    }
                    if let Err(rhs_err) = rhs {
                        errors.extend(rhs_err);
                    }

                    Err(errors)
                }
            }
        })
        .map_postfix(|lhs, op| -> Result<Expr, Vec<WhammError>> {
            match lhs {
                Ok(lhs) => {
                    let op_rule = op.as_rule();
                    let op_span = op.as_span();
                    let target = type_from_rule(op.into_inner().next().unwrap(), line_idx)?;

                    let op = match op_rule {
                        Rule::cast => UnOp::Cast { target },
                        rule => {
                            return Err(vec![ErrorGen::get_parse_error(
                                Some(UNEXPECTED_ERR_MSG.to_string()),
                                Some(line_idx.linecol(op_span)),
                                vec![Rule::cast],
                                vec![rule],
                            )]);
                        }
                    };
                    let loc = lhs.loc().clone();

                    Ok(Expr::UnOp {
                        op,
                        expr: Box::new(lhs),
                        done_on: None,
                        loc,
                    })
                }
                Err(errors) => Err(errors),
            }
        })
        .parse(pairs)?;

    let expr = rebalance_logical_chain(expr);

    check_expr_depth(&expr)?;

    Ok(expr)
}

fn too_deeply_nested_error(line_col: Option<LineColLocation>) -> WhammError {
    ErrorGen::get_parse_error(
        Some(format!(
            "expression is nested too deeply (exceeds the maximum nesting depth \
             of {MAX_NESTING_DEPTH}); split it into smaller expressions"
        )),
        line_col,
        vec![],
        vec![],
    )
}

/// Reject an expression nested deeply enough to risk a native stack overflow
fn check_expr_depth(expr: &Expr) -> Result<(), Vec<WhammError>> {
    if expr_depth(expr) > MAX_NESTING_DEPTH {
        Err(vec![too_deeply_nested_error(
            expr.loc().as_ref().map(|l| l.line_col.clone()),
        )])
    } else {
        Ok(())
    }
}

/// Rebalance a left-nested `&&`/`||` chain into a balanced tree
fn rebalance_logical_chain(expr: Expr) -> Expr {
    let chain_op = match &expr {
        Expr::BinOp { op, .. } if matches!(op, BinOp::And | BinOp::Or) => op.clone(),
        _ => return expr,
    };
    let loc = expr.loc().clone();

    let mut operands = Vec::new();
    let mut node = expr;
    loop {
        match node {
            Expr::BinOp { lhs, op, rhs, .. } if op == chain_op => {
                operands.push(*rhs);
                node = *lhs;
            }
            other => {
                operands.push(other);
                break;
            }
        }
    }
    // restore left-to-right operand order
    operands.reverse();

    // Rebuild as a balanced tree (iterative, depth O(log n)).
    let mut level = operands;
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        let mut iter = level.into_iter();
        while let Some(a) = iter.next() {
            match iter.next() {
                Some(b) => next.push(Expr::BinOp {
                    lhs: Box::new(a),
                    op: chain_op.clone(),
                    rhs: Box::new(b),
                    done_on: None,
                    loc: loc.clone(),
                }),
                None => next.push(a),
            }
        }
        level = next;
    }
    level
        .into_iter()
        .next()
        .expect("logical chain always has at least one operand")
}

fn expr_depth(expr: &Expr) -> usize {
    let mut max_depth = 0;
    let mut stack = vec![(expr, 1usize)];
    while let Some((e, depth)) = stack.pop() {
        max_depth = max_depth.max(depth);
        match e {
            Expr::UnOp { expr, .. } => stack.push((expr, depth + 1)),
            Expr::Ternary {
                cond, conseq, alt, ..
            } => {
                stack.push((cond, depth + 1));
                stack.push((conseq, depth + 1));
                stack.push((alt, depth + 1));
            }
            Expr::BinOp { lhs, rhs, .. } => {
                stack.push((lhs, depth + 1));
                stack.push((rhs, depth + 1));
            }
            Expr::Call {
                fn_target, args, ..
            } => {
                stack.push((fn_target, depth + 1));
                for arg in args {
                    stack.push((arg, depth + 1));
                }
            }
            Expr::MapGet { key, .. } => stack.push((key, depth + 1)),
            Expr::TupleGet { tuple, .. } => stack.push((tuple, depth + 1)),
            Expr::VarId { .. } | Expr::Primitive { .. } => {}
        }
    }
    max_depth
}

/// Scan the raw source for the maximum bracket nesting depth
fn check_source_nesting(script: &str) -> Result<(), usize> {
    let bytes = script.as_bytes();
    let mut depth: usize = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                // Skip a string literal, honoring `\` escapes.
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => i += 2,
                        b'"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                // Line comment: skip to end of line.
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                // Block comment (nestable, matching the grammar).
                let mut nest = 1usize;
                i += 2;
                while i < bytes.len() && nest > 0 {
                    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        nest += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        nest -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                if depth > MAX_NESTING_DEPTH {
                    return Err(i);
                }
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
        i += 1;
    }
    Ok(())
}

fn expr_primary(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    match pair.as_rule() {
        Rule::lib_call => handle_lib_call(pair, line_idx),
        Rule::fn_call => handle_fn_call(pair, line_idx),
        Rule::ID => Ok(handle_id(pair, line_idx, Definition::User)),
        Rule::tuple => handle_tuple(pair, line_idx),
        Rule::INT => handle_int(pair, line_idx),
        Rule::FLOAT => handle_float(pair, line_idx),
        Rule::BOOL => handle_bool(pair, line_idx),
        Rule::STRING => handle_string(pair, line_idx),
        Rule::get_map => handle_map_get(pair, line_idx),
        Rule::get_tuple => handle_tuple_get(pair, line_idx),
        _ => expr_from_pair(pair, line_idx),
    }
}

// ================================
// = LOWER-LEVEL HELPER FUNCTIONS =
// ================================

// PROBE MATCH RULES

fn probe_rule_from_rule(pair: Pair<Rule>, line_idx: &LineIndex, err: &mut ErrorGen) -> ProbeRule {
    let rule_as_str = pair.as_str();
    let mut parts = pair.into_inner();

    let simplified = if let Some((prefix, postfix)) = rule_as_str.split_once("(") {
        let (_, after) = postfix.split_once(")").unwrap();
        format!("{prefix}{after}")
    } else {
        rule_as_str.to_string()
    };

    let str_parts = simplified.split(':');

    let mut probe_rule = ProbeRule::new();
    let mut contents: Vec<String> = vec![];
    let mut next = parts.next();
    for s in str_parts {
        if s.trim().is_empty() {
            probe_rule.add_rule_def(RulePart::new("*".to_string(), None));
            contents.push("*".to_string());
            continue;
        }

        let mut rule_part = match next {
            Some(part) => match part.as_rule() {
                Rule::PROBE_ID => {
                    next = parts.next();
                    probe_rule_part_from_rule(part.clone(), line_idx, err)
                }
                _ => {
                    next = parts.next();
                    RulePart::new("*".to_string(), None)
                }
            },
            None => {
                break;
            }
        };

        // check if this probe part declares type parameters (`<T: numeric, U>`)
        if let Some(n) = next.clone() {
            if matches!(n.as_rule(), Rule::GENERIC_HEADER) {
                rule_part.type_params = handle_generic_header(n.into_inner(), line_idx, err);
                next = parts.next();
            }
        }

        // check if there is type info associated with this probe part
        if let Some(n) = next.clone() {
            if matches!(n.as_rule(), Rule::TY_BOUNDS) {
                let mut param_pairs = n.into_inner();

                let mut params = vec![];
                let mut next_param = param_pairs.next();
                while let Some(n) = &next_param {
                    if matches!(n.as_rule(), Rule::param) {
                        if let Some(param) = handle_param(
                            n.clone().into_inner(),
                            line_idx,
                            Definition::CompilerDynamic,
                            err,
                        ) {
                            params.push(param)
                        }
                        next_param = param_pairs.next();
                    } else {
                        break;
                    }
                }

                // let params = handle_params(&mut parts, err);
                next = parts.next();
                rule_part.ty_info = params;
            }
        }
        probe_rule.add_rule_def(rule_part);
    }
    probe_rule
}

fn probe_rule_part_from_rule(
    pair: Pair<Rule>,
    line_idx: &LineIndex,
    err: &mut ErrorGen,
) -> RulePart {
    match pair.as_rule() {
        Rule::PROBE_ID => {
            let name: String = pair.as_str().parse().unwrap();
            let id_line_col = line_idx.linecol(pair.as_span());

            RulePart::new(
                name,
                Some(Location {
                    line_col: id_line_col,
                    path: None,
                }),
            )
        }
        rule => {
            err.parse_error(
                Some(UNEXPECTED_ERR_MSG.to_string()),
                Some(line_idx.linecol(pair.as_span())),
                vec![Rule::PROBE_ID],
                vec![rule],
            );
            RulePart::default()
        }
    }
}

// TYPES
fn type_from_rule_handler(pair: Pair<Rule>, line_idx: &LineIndex, err: &mut ErrorGen) -> DataType {
    match type_from_rule(pair, line_idx) {
        Ok(ty) => ty,
        Err(errors) => {
            let _ = err.add_errors(errors);
            DataType::BoundVar(Box::new(GenericConstraint::Top))
        }
    }
}

pub fn type_from_rule(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<DataType, Vec<WhammError>> {
    match pair.as_rule() {
        Rule::TY_U8 => Ok(DataType::U8),
        Rule::TY_I8 => Ok(DataType::I8),
        Rule::TY_U16 => Ok(DataType::U16),
        Rule::TY_I16 => Ok(DataType::I16),
        Rule::TY_U32 => Ok(DataType::U32),
        Rule::TY_I32 => Ok(DataType::I32),
        Rule::TY_F32 => Ok(DataType::F32),
        Rule::TY_U64 => Ok(DataType::U64),
        Rule::TY_I64 => Ok(DataType::I64),
        Rule::TY_F64 => Ok(DataType::F64),
        Rule::TY_BOOL => Ok(DataType::Boolean),
        Rule::TY_STRING => Ok(DataType::Str),
        Rule::TY_BYTES => Ok(DataType::Bytes),
        Rule::TY_FUNCREF => Ok(DataType::FuncRef),
        Rule::TY_ANY => Ok(DataType::BoundVar(Box::new(GenericConstraint::Top))),
        Rule::TY_TYPEPARAM => Ok(DataType::TypeParam(pair.as_str().to_string())),
        Rule::TY_TUPLE => {
            let mut tuple_content_types = vec![];
            for p in pair.into_inner() {
                tuple_content_types.push(type_from_rule(p, line_idx)?);
            }
            if tuple_content_types.is_empty() {
                Ok(DataType::empty_tuple())
            } else {
                Ok(DataType::Tuple {
                    ty_info: tuple_content_types,
                })
            }
        }
        Rule::TY_MAP => {
            let mut pair = pair.into_inner();
            let key_ty_rule = pair.next().unwrap();
            let val_ty_rule = pair.next().unwrap();

            let key_ty = type_from_rule(key_ty_rule, line_idx)?;
            let val_ty = type_from_rule(val_ty_rule, line_idx)?;

            Ok(DataType::Map {
                key_ty: Box::new(key_ty),
                val_ty: Box::new(val_ty),
            })
        }
        rule => Err(vec![ErrorGen::get_parse_error(
            Some(UNEXPECTED_ERR_MSG.to_string()),
            Some(line_idx.linecol(pair.as_span())),
            vec![
                Rule::TY_U8,
                Rule::TY_I8,
                Rule::TY_U16,
                Rule::TY_I16,
                Rule::TY_U32,
                Rule::TY_I32,
                Rule::TY_F32,
                Rule::TY_U64,
                Rule::TY_I64,
                Rule::TY_F64,
                Rule::TY_BOOL,
                Rule::TY_STRING,
                Rule::TY_BYTES,
                Rule::TY_TUPLE,
                Rule::TY_MAP,
            ],
            vec![rule],
        )]),
    }
}

// EXPRESSIONS

fn handle_id(pair: Pair<Rule>, line_idx: &LineIndex, definition: Definition) -> Expr {
    Expr::VarId {
        definition,
        name: pair.as_str().parse().unwrap(),
        loc: Some(Location {
            line_col: line_idx.linecol(pair.as_span()),
            path: None,
        }),
    }
}

fn handle_tuple(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    let pair_line_col = line_idx.linecol(pair.as_span());
    let mut vals = vec![];

    for inner in pair.into_inner() {
        match expr_from_pair(inner, line_idx) {
            Ok(expr) => vals.push(expr),
            other => {
                return other;
            }
        }
    }

    Ok(Expr::Primitive {
        val: Value::Tuple {
            ty: DataType::empty_tuple(),
            vals,
        },
        loc: Some(Location {
            line_col: pair_line_col,
            path: None,
        }),
    })
}

pub fn handle_int(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    let pair = pair.into_inner().next().unwrap();
    // Uppercase and strip underscores for uniform parsing.
    let token = pair.as_str().to_uppercase().replace("_", "");

    let (to_parse, fmt) = match pair.as_rule() {
        Rule::int_hex => {
            // Strip the "0X" prefix before parsing; hex is always positive per grammar.
            let to_parse = token.strip_prefix("0X").unwrap().to_string();
            (to_parse, NumFmt::Hex)
        }
        Rule::int_bin => {
            // Strip the "0B" prefix; binary is always positive per grammar.
            let to_parse = token.strip_prefix("0B").unwrap().to_string();
            (to_parse, NumFmt::Bin)
        }
        Rule::int => (token.clone(), NumFmt::Dec),
        rule => {
            return Err(vec![ErrorGen::get_parse_error(
                Some(UNEXPECTED_ERR_MSG.to_string()),
                Some(line_idx.linecol(pair.as_span())),
                vec![Rule::int_hex, Rule::int_bin, Rule::int],
                vec![rule],
            )])
        }
    };

    // Parse as i128 (covers all signed ranges); fall back to u128 for large
    // positive hex/bin values (e.g. 0xFFFFFFFFFFFFFFFF = u64::MAX).
    let raw = i128::from_str_radix(&to_parse, fmt.base())
        .or_else(|_| u128::from_str_radix(&to_parse, fmt.base()).map(|v| v as i128))
        .map_err(|_| {
            vec![ErrorGen::get_parse_error(
                Some(format!("Failed to parse integer literal: {token}")),
                Some(line_idx.linecol(pair.as_span())),
                vec![],
                vec![],
            )]
        })?;

    Ok(Expr::Primitive {
        val: Value::NumericLiteral { raw, fmt, token },
        loc: Some(Location {
            line_col: line_idx.linecol(pair.as_span()),
            path: None,
        }),
    })
}

pub fn handle_float(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    let pair = pair.into_inner().next().unwrap();
    // make lowercase and remove all '_'
    let token = pair.as_str().to_lowercase().replace("_", "");

    // num digits required is unknown, figure it out!
    let (val, ty) = if let Ok(val) = f32::from_str(&token) {
        let mut res = (NumLit::f32(val), DataType::F32);
        if val.is_infinite() && !token.contains("inf") {
            // try to parse as f64
            if let Ok(new_val) = f64::from_str(&token) {
                if !new_val.is_infinite() {
                    res = (NumLit::f64(new_val), DataType::F64)
                }
            }
        }
        res
    } else if let Ok(val) = f64::from_str(&token) {
        (NumLit::f64(val), DataType::F64)
    } else {
        return Err(vec![ErrorGen::get_parse_error(
            Some(format!("Failed to parse value into f32 OR f64: {token}")),
            Some(line_idx.linecol(pair.as_span())),
            vec![],
            vec![],
        )]);
    };

    Ok(Expr::Primitive {
        val: Value::Number {
            val,
            ty,
            token: token.to_string(),
            fmt: NumFmt::Dec,
        },
        loc: Some(Location {
            line_col: line_idx.linecol(pair.as_span()),
            path: None,
        }),
    })
}

fn handle_bool(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    let val = pair.as_str().parse::<bool>().unwrap();

    Ok(Expr::Primitive {
        val: Value::Boolean { val },
        loc: Some(Location {
            line_col: line_idx.linecol(pair.as_span()),
            path: None,
        }),
    })
}

fn handle_string(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    let span = pair.as_span();

    let mut val = String::new();

    for p in pair.into_inner() {
        match p.as_rule() {
            Rule::normal_char => val.push_str(p.as_str()),
            Rule::escape => {
                let inner = p.into_inner().next().unwrap();
                match inner.as_rule() {
                    Rule::predefined_escape => match inner.as_str() {
                        "n" => val.push('\n'),
                        "r" => val.push('\r'),
                        "t" => val.push('\t'),
                        "\"" => val.push('"'),
                        "'" => val.push('\''),
                        "\\" => val.push('\\'),
                        "0" => val.push('\0'),
                        _ => unreachable!(),
                    },
                    Rule::hex_escape => {
                        let hex = &inner.as_str()[1..];
                        let byte = u8::from_str_radix(hex, 16).unwrap();
                        val.push(byte as char);
                    }
                    Rule::unicode_escape => {
                        let s = inner.as_str();
                        let hex = &s[2..s.len() - 1];
                        let codepoint = match u32::from_str_radix(hex, 16) {
                            Ok(codepoint) => codepoint,
                            Err(_) => {
                                return Err(vec![ErrorGen::get_parse_error(
                                    Some(format!(
                                        "invalid unicode escape `\\u{{{hex}}}`: value is out of range"
                                    )),
                                    Some(line_idx.linecol(span)),
                                    vec![],
                                    vec![],
                                )]);
                            }
                        };
                        match char::from_u32(codepoint) {
                            Some(c) => val.push(c),
                            None => {
                                return Err(vec![ErrorGen::get_parse_error(
                                    Some(format!(
                                        "invalid unicode escape `\\u{{{hex}}}`: not a valid Unicode scalar value"
                                    )),
                                    Some(line_idx.linecol(span)),
                                    vec![],
                                    vec![],
                                )]);
                            }
                        }
                    }
                    _ => unreachable!(),
                }
            }
            _ => unreachable!(),
        }
    }

    if val.starts_with('\"') {
        val = val
            .strip_prefix('\"')
            .expect("Should never get here...")
            .to_string();
    }
    if val.ends_with('\"') {
        val = val
            .strip_suffix('\"')
            .expect("Should never get here...")
            .to_string();
    }

    Ok(Expr::Primitive {
        val: Value::Str { val },
        loc: Some(Location {
            line_col: line_idx.linecol(span),
            path: None,
        }),
    })
}

fn handle_tuple_get(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    let loc = line_idx.linecol(pair.clone().as_span());
    let mut inner = pair.into_inner();

    // First element is the ID (root variable)
    let id_pair = inner.next().unwrap();
    let mut expr = handle_id(id_pair, line_idx, Definition::User);

    // Remaining elements are TUPLE_IDX digit strings, one per access level
    for idx_pair in inner {
        let index: u32 = match idx_pair.as_str().parse() {
            Ok(index) => index,
            Err(_) => {
                return Err(vec![ErrorGen::get_parse_error(
                    Some(format!(
                        "tuple index `{}` is too large (must fit in a u32)",
                        idx_pair.as_str()
                    )),
                    Some(line_idx.linecol(idx_pair.as_span())),
                    vec![],
                    vec![],
                )]);
            }
        };
        expr = Expr::TupleGet {
            tuple: Box::new(expr),
            index,
            loc: Some(Location {
                line_col: loc.clone(),
                path: None,
            }),
        };
    }

    Ok(expr)
}

fn handle_map_get(pair: Pair<Rule>, line_idx: &LineIndex) -> Result<Expr, Vec<WhammError>> {
    let loc = line_idx.linecol(pair.clone().as_span());
    let mut pairs = pair.into_inner();
    let map = pairs.next().unwrap();
    let key = pairs.next().unwrap();

    //this SHOULD be a VarId
    let map_name = match expr_primary(map, line_idx) {
        Ok(Expr::VarId { name, .. }) => name,
        Ok(_) => {
            return Err(vec![ErrorGen::get_parse_error(
                Some("Map access target must be a variable identifier".to_string()),
                None,
                vec![],
                vec![],
            )]);
        }
        Err(errors) => {
            return Err(errors);
        }
    };
    let key_expr = match expr_primary(key, line_idx) {
        Ok(expr) => expr,
        Err(errors) => {
            return Err(errors);
        }
    };
    Ok(Expr::MapGet {
        map: map_name,
        key: Box::new(key_expr),
        loc: Some(Location {
            line_col: loc,
            path: None,
        }),
    })
}
