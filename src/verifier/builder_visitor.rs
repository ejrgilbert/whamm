#![allow(clippy::too_many_arguments)]
use crate::common::error::ErrorGen;
use crate::generator::ast::StackReq;
use crate::parser::provider_handler::{BoundFunc, BoundVar, Event, Package, Probe, Provider};
use crate::parser::types as parser_types;
use crate::parser::types::{
    BoundFunction, DeclModifiers, Definition, FnId, Global, WhammVisitorMut,
};
use crate::verifier::builder_visitor::parser_types::Location;
use crate::verifier::types::{FoldClass, Record, ScopeType, SymbolTable, ValueLiveness};
use crate::verifier::verifier::{check_duplicate_id, check_duplicate_id_in_curr_scope};
use itertools::Itertools;
use parser_types::{
    traverse_block_mut, traverse_expr_mut, Block, DataType, Expr, Fn, Group, Script, Statement,
    Value, Whamm,
};
use std::collections::{HashMap, HashSet};
use wirm::ir::id::FunctionID;
use wirm::wasmparser::ExternalKind;
use wirm::Module;

const UNEXPECTED_ERR_MSG: &str = "SymbolTableBuilder: Looks like you've found a bug...please report this behavior! Exiting now...";

pub struct SymbolTableBuilder<'a, 'ir> {
    pub table: SymbolTable,
    pub user_libs: &'a HashMap<String, (Option<String>, Module<'ir>)>,
    pub err: &'a mut ErrorGen,
    pub curr_whamm: Option<usize>,  // indexes into this::table::records
    pub curr_script: Option<usize>, // indexes into this::table::records
    pub curr_provider: Option<usize>, // indexes into this::table::records
    pub curr_package: Option<usize>, // indexes into this::table::records
    pub curr_event: Option<usize>,  // indexes into this::table::records
    pub curr_mode: Option<usize>,   // indexes into this::table::records
    pub curr_probe: Option<usize>,  // indexes into this::table::records
    pub curr_fn: Option<usize>,     // indexes into this::table::records

    // track the derived variables that need to be defined
    pub aliases: HashMap<String, String>,
    pub used_derived_vars: HashSet<String>,
    pub derived_vars: HashMap<String, (DataType, Expr)>,

    // bookkeeping for boundfunctions
    pub req_args: StackReq,
}
impl SymbolTableBuilder<'_, '_> {
    fn add_script(&mut self, script: &mut Script) {
        /*check_duplicate_id is necessary to make sure we don't try to have 2 records with the same string pointing to them in the hashmap.
        In some cases, it gives a non-fatal error, but in others, it is fatal. Thats why if it finds any error, we return here ->
        just in case it is non-fatal to avoid having 2 strings w/same name in record */
        if check_duplicate_id(
            &script.id.to_string(),
            &None,
            &Definition::CompilerStatic,
            &self.table,
            self.err,
        ) {
            return;
        }

        // create record
        let script_rec = Record::Script {
            user_libs: vec![],
            fns: vec![],
            globals: vec![],
            providers: vec![],
        };

        // Add script to scope
        let id = self.table.put(script.id.to_string(), script_rec);

        // Add script to current whamm record
        match self.table.get_record_mut(self.curr_whamm.unwrap()).unwrap() {
            Record::Whamm { scripts, .. } => {
                scripts.push(id);
            }
            _ => {
                unreachable!("{}", UNEXPECTED_ERR_MSG);
            }
        }

        // enter script scope
        self.table.add_and_enter_new_scope();
        self.curr_script = Some(id);

        // set scope name and type
        self.table
            .set_curr_scope_info(script.id.to_string(), ScopeType::Script);
        self.table.set_curr_script(id);
        script.scope_id = self.table.curr_scope_id();
    }
    fn add_provider(&mut self, provider: &mut Provider) {
        // Avoid two records with the same string key in this scope's record map.
        if self
            .table
            .lookup_in_curr_scope(&provider.def.name)
            .is_some()
        {
            return;
        }

        // create record
        let provider_rec = Record::Provider {
            fns: vec![],
            vars: vec![],
            packages: vec![],
        };

        // Add provider to scope
        let id = self.table.put(provider.def.name.clone(), provider_rec);

        // Add provider to current script record
        match self
            .table
            .get_record_mut(self.curr_script.unwrap())
            .unwrap()
        {
            Record::Script { providers, .. } => {
                providers.push(id);
            }
            _ => {
                unreachable!("{}", UNEXPECTED_ERR_MSG);
            }
        }

        // enter provider scope
        self.table.add_and_enter_new_scope();
        self.curr_provider = Some(id);

        // set scope name and type
        self.table
            .set_curr_scope_info(provider.def.name.clone(), ScopeType::Provider);
        provider.scope_id = self.table.curr_scope_id();
    }

    fn add_package(&mut self, package: &mut Package) {
        // Avoid two records with the same string key in this scope's record map.
        if self.table.lookup_in_curr_scope(&package.def.name).is_some() {
            return;
        }

        // create record
        let package_rec = Record::Package {
            fns: vec![],
            vars: vec![],
            events: vec![],
        };

        // Add package to scope
        let id = self.table.put(package.def.name.clone(), package_rec);

        // Add package to current provider record
        match self.table.get_record_mut(self.curr_provider.unwrap()) {
            Some(Record::Provider { packages, .. }) => {
                packages.push(id);
            }
            _ => {
                unreachable!("{}", UNEXPECTED_ERR_MSG);
            }
        }

        // enter package scope
        self.table.add_and_enter_new_scope();
        self.curr_package = Some(id);

        // set scope name and type
        self.table
            .set_curr_scope_info(package.def.name.clone(), ScopeType::Package);
        package.scope_id = self.table.curr_scope_id();
    }

    fn add_event(&mut self, event: &mut Event) -> bool {
        // check if event name collides with another record in this scope
        if self.table.lookup_in_curr_scope(&event.def.name).is_some() {
            return false;
        }

        // create record
        let event_rec = Record::Event {
            fns: vec![],
            vars: vec![],
            modes: vec![],
        };

        // Add event to scope
        let id = self.table.put(event.def.name.clone(), event_rec);

        // Add event to current package record
        match self
            .table
            .get_record_mut(self.curr_package.unwrap())
            .unwrap()
        {
            Record::Package { events, .. } => {
                events.push(id);
            }
            _ => {
                unreachable!("{}", UNEXPECTED_ERR_MSG);
            }
        }

        // enter event scope
        self.table.add_and_enter_new_scope();
        self.curr_event = Some(id);

        // set scope name and type
        self.table
            .set_curr_scope_info(event.def.name.clone(), ScopeType::Event);
        event.scope_id = self.table.curr_scope_id();
        true
    }

    fn add_probe(&mut self, probe: &mut Probe) {
        // TODO -- factor this to reduce duplicate code!
        if self.table.lookup(&probe.kind.name()).is_none() {
            // Add mode to scope
            let mode_rec = Record::Mode { probes: vec![] };
            let id = self.table.put(probe.kind.name(), mode_rec);
            self.curr_mode = Some(id);

            // Add probe to current event record
            match self.table.get_record_mut(self.curr_event.unwrap()) {
                Some(Record::Event { modes, .. }) => {
                    modes.push(id);
                }
                _ => {
                    unreachable!("{UNEXPECTED_ERR_MSG} Should be able to find the current event in the symbol table.");
                }
            }

            // enter the NEW mode scope
            self.table.add_and_enter_new_scope();
            self.table
                .set_curr_scope_info(probe.kind.name(), ScopeType::Mode);
        } else {
            // enter the already-existing mode scope
            self.table.enter_named_scope(&probe.kind.name());
        }

        // NOTE: Had to duplicate this with a slight difference due to Rust mutable reference rules...
        let mode_probe_idx = if let Some(rec_id) = self.table.lookup(&probe.kind.name()) {
            self.curr_mode = Some(rec_id);
            // This probe mode already exists for the event! Directly edit this one
            let Some(Record::Mode { probes }) = self.table.get_record_mut(rec_id) else {
                unreachable!("{UNEXPECTED_ERR_MSG} Could not find record with id: {rec_id}");
            };

            // need to use this as the probe's scope ID
            probes.len()
        } else {
            unreachable!("{UNEXPECTED_ERR_MSG} Should be able to find the probe kind in the symbol table (already visited that scope)!");
        };
        probe.mode_probe_idx = mode_probe_idx;
        let probe_name = mode_probe_idx.to_string();

        // Add probe record
        let probe_rec = Record::Probe {
            fns: vec![],
            vars: vec![],
        };
        let id = self.table.put(probe_name.clone(), probe_rec);

        if let Some(rec_id) = self.table.lookup(&probe.kind.name()) {
            self.curr_mode = Some(rec_id);
            // This probe mode already exists for the event! Directly edit this one
            let Some(Record::Mode { probes }) = self.table.get_record_mut(rec_id) else {
                unreachable!("Could not find record with id: {rec_id}");
            };

            // add probe to the current mode
            probes.push(id);
        } else {
            unreachable!("{UNEXPECTED_ERR_MSG} Should be able to find the probe kind in the symbol table (already visited that scope)!");
        };

        self.curr_probe = Some(id);
        // enter probe scope
        self.table.add_and_enter_new_scope();

        // set scope name and type
        self.table.set_curr_scope_info(probe_name, ScopeType::Probe);

        probe.scope_id = self.table.curr_scope_id();
    }

    fn add_user_lib(&mut self, lib_name: &String, loc: &Option<Location>) {
        // NOTE -- we don't have a Library scope! This is because the library
        // functions should be globally accessible within the scope of the
        // script. Not having a scope for the Library supports this!

        if let Some((_, lib_module)) = self.user_libs.get(lib_name) {
            // add user library to the current scope (should be Script)
            // enters a new scope (named 'lib_name')
            // for each exported function in 'lib_module':
            //   -- add new function to the lib scope
            //   -- with the right type information
            // THEN:
            // -- should be able to do a normal function call AND type check
            // -- (after looking up the library scope in the table)
            if check_duplicate_id(lib_name, &None, &Definition::User, &self.table, self.err) {
                return;
            }

            let lib_id = self.table.put(
                lib_name.clone(),
                Record::Library {
                    mem_id: Default::default(),
                    fns: Default::default(),
                },
            );
            match self.table.get_record_mut(self.curr_script.unwrap()) {
                Some(Record::Script { user_libs, .. }) => {
                    user_libs.push(lib_id);
                }
                _ => {
                    unreachable!("{}", UNEXPECTED_ERR_MSG);
                }
            }

            for export in lib_module.exports.iter() {
                // we don't care about non-function exports
                if let ExternalKind::Func = export.kind {
                    let func = lib_module.functions.get(FunctionID(export.index));
                    if let Some(ty) = lib_module.types.get(func.get_type_id()) {
                        let mut params = vec![];
                        for p in ty.params().unwrap().iter() {
                            params.push(DataType::from_wasm_type(p));
                        }
                        let mut results = vec![];
                        for p in ty.results().unwrap().iter() {
                            results.push(DataType::from_wasm_type(p));
                        }
                        let fn_name = export.name.clone();
                        let fn_rec = Record::LibFn {
                            name: fn_name.clone(),
                            def: Definition::User,
                            params,
                            results,
                            addr: None,
                            loc: None,
                        };

                        // Add fn to library
                        let id = self.table.put(fn_name.clone(), fn_rec);
                        match self.table.get_record_mut(lib_id) {
                            Some(Record::Library { fns, .. }) => {
                                fns.insert(fn_name.clone(), id);
                            }
                            _ => {
                                panic!("{}", UNEXPECTED_ERR_MSG);
                            }
                        }
                    } else {
                        panic!(
                            "UserLib: Could not find type ID for function {}",
                            export.name
                        );
                    }
                }
            }
        } else {
            self.err.parse_error_at_loc(
                Some("The script uses a library, but it wasn't configured in the CLI".to_string()),
                loc.clone(),
            );
        }
    }

    fn add_fn(&mut self, f: &mut Fn) {
        let f_id: &FnId = &f.name;
        //if there is another id with the same name in the table -> should cause an error because 2 functions with the same name
        if let Some(other_fn_id) = self.table.lookup(&f_id.name) {
            //check if the other id has a record
            if let Some(other_rec) = self.table.get_record(other_fn_id) {
                let curr_loc = &f_id.loc;
                let other_loc = other_rec.loc();
                match (curr_loc, other_loc) {
                    //case for both having loc -> both user def
                    (Some(curr_loc), Some(other_loc)) => {
                        self.err.duplicate_identifier_error(
                            f_id.name.clone(),
                            Some(curr_loc.line_col.clone()),
                            Some(other_loc.line_col.clone()),
                        );
                    }
                    //case for curr having a location and other doesn't -> either other is comp_def or there is compiler error
                    (Some(curr_loc), None) => {
                        //make sure it is actually comp def
                        if other_rec.is_comp_defined() {
                            self.err.compiler_fn_overload_error(
                                f_id.name.clone(),
                                Some(curr_loc.line_col.clone()),
                            );
                        } else {
                            //case for no location but not comp def
                            panic!("{}", UNEXPECTED_ERR_MSG);
                        }
                    }
                    //case for curr not having a loc -> shouldn't happen: either user def without a loc or 2 comp def with same name
                    (None, _) => {
                        unreachable!("No location found for function conflicting with compiler def function. User-def fn has no location, or 2 compiler-def functions with same ID"
                        );
                    }
                }
            } else {
                // This should never be the case -> ID is in the table but doesn't have a record associated with it
                unreachable!("{}", UNEXPECTED_ERR_MSG);
            };
        }
        //This MUST run if the above wasn't a fatal error -> otherwise there are scoping errors
        // create record
        let fn_rec = Record::Fn {
            name: f.name.clone(),
            runnable_in_report_decl_init: f.runnable_in_report_decl_init,
            def: f.def,
            params: vec![],
            ret_ty: f.results.clone(),
            addr: None,
            loc: f.name.loc.clone(),
            req_args: self.req_args.clone(),
        };

        // Add fn to scope
        let id = self.table.put(f.name.name.clone(), fn_rec);

        // add fn record to the current record
        self.add_fn_id_to_curr_rec(id);

        // enter fn scope
        self.table.add_and_enter_new_scope();
        self.curr_fn = Some(id);

        // set scope name and type
        self.table
            .set_curr_scope_info(f.name.name.clone(), ScopeType::Fn);
        f.scope_id = self.table.curr_scope_id();

        // visit parameters
        f.params
            .iter_mut()
            .for_each(|param| self.visit_formal_param(param));
    }

    fn add_global_id_to_curr_rec(&mut self, id: usize) {
        match self.table.get_curr_rec_mut() {
            Some(Record::Whamm { globals, .. })
            | Some(Record::Script { globals, .. })
            | Some(Record::Provider { vars: globals, .. })
            | Some(Record::Package { vars: globals, .. })
            | Some(Record::Event { vars: globals, .. })
            | Some(Record::Probe { vars: globals, .. }) => {
                globals.push(id);
            }
            _ => {
                unreachable!("{}", UNEXPECTED_ERR_MSG);
            }
        }
    }

    fn add_fn_id_to_curr_rec(&mut self, id: usize) {
        match self.table.get_curr_rec_mut() {
            Some(Record::Whamm { fns, .. })
            | Some(Record::Script { fns, .. })
            | Some(Record::Provider { fns, .. })
            | Some(Record::Package { fns, .. })
            | Some(Record::Event { fns, .. })
            | Some(Record::Probe { fns, .. }) => {
                fns.push(id);
            }
            _ => {
                unreachable!("{}", UNEXPECTED_ERR_MSG);
            }
        }
    }

    fn add_param(&mut self, var_id: &Expr, ty: &DataType) {
        let (name, def) = match var_id {
            Expr::VarId {
                name, definition, ..
            } => (name, *definition),
            _ => {
                unreachable!("{}", UNEXPECTED_ERR_MSG)
            }
        };

        // create record
        let param_rec = Record::Var {
            ty: ty.clone(),
            value: None,
            def,
            addr: None,
            fold_class: FoldClass::default(),
            liveness: ValueLiveness::ProbeLocal,
            requires: Vec::new(),
            loc: var_id.loc().clone(),
        };

        // add var to scope
        let id = self.table.put(name.clone(), param_rec);

        // add param to fn record
        match self.table.get_record_mut(self.curr_fn.unwrap()) {
            Some(Record::Fn { params, .. }) => {
                params.push(id);
            }
            _ => {
                unreachable!("{}", UNEXPECTED_ERR_MSG);
            }
        }
    }

    /// Insert `global` record into scope
    fn add_global(
        &mut self,
        ty: DataType,
        name: String,
        value: Option<Value>,
        definition: Definition,
        requires: Vec<String>,
        loc: Option<Location>,
        liveness: ValueLiveness,
    ) {
        // If bound var/user var shadow each other
        let is_bound_var_shadow =
            self.table.existing_var_is_comp(&name) == Some(!definition.is_comp_defined());
        if !is_bound_var_shadow
            && check_duplicate_id_in_curr_scope(&name, &loc, &definition, &self.table, self.err)
        {
            // only bad if dupe in CURRENT scope, not shadowing parent
            return;
        }
        // Add global to scope
        let id = self.table.put(
            name.clone(),
            Record::Var {
                ty,
                value,
                def: definition,
                addr: None,
                fold_class: FoldClass::default(),
                liveness,
                requires,
                loc,
            },
        );

        // add global record to the current record
        self.add_global_id_to_curr_rec(id);
    }

    fn visit_bound_vars(&mut self, vars: &[BoundVar]) -> (Vec<String>, Vec<String>) {
        let mut aliases = HashMap::new();
        let mut derived = HashMap::new();
        for BoundVar {
            name,
            ty,
            derived_from,
            requires,
            lifetime,
            ..
        } in vars.iter()
        {
            if let Some(derived_from) = derived_from {
                if let Expr::VarId { name: alias, .. } = derived_from {
                    // this is a simple alias!
                    aliases.insert(name.clone(), alias.clone());
                } else if let Expr::Primitive { val, .. } = derived_from {
                    // This is a simple value that can be folded away.
                    // Resolve any NumericLiteral to a concrete Number using the declared type
                    // so that downstream passes (ExprFolder, emitter) never see an unresolved literal.
                    let resolved_val = if let Value::NumericLiteral { raw, fmt, token } = val {
                        if let Some(num_lit) = Value::num_lit_from_raw(*raw, ty) {
                            Value::Number {
                                val: num_lit,
                                ty: ty.clone(),
                                token: token.clone(),
                                fmt: fmt.clone(),
                            }
                        } else {
                            val.clone()
                        }
                    } else {
                        val.clone()
                    };
                    self.add_global(
                        ty.clone(),
                        name.clone(),
                        Some(resolved_val),
                        *lifetime,
                        requires.clone(),
                        None,
                        ValueLiveness::Persistent,
                    );
                } else {
                    // Add derived globals to the probe body itself (to calculate the value)
                    derived.insert(name.clone(), (ty.clone(), derived_from.clone()));
                }
            } else {
                // Add other globals to the scope itself
                self.add_global(
                    ty.clone(),
                    name.clone(),
                    None,
                    *lifetime,
                    requires.clone(),
                    None,
                    ValueLiveness::Persistent,
                );
            }
        }

        let to_remove_alias = aliases.keys().cloned().collect_vec();
        let to_remove_vars = derived.keys().cloned().collect_vec();
        self.aliases.extend(aliases.clone());
        for (_, expr) in derived.values_mut() {
            self.visit_expr(expr);
        }
        self.derived_vars.extend(derived.clone());

        (to_remove_alias, to_remove_vars)
    }
    fn remove_bound_data(&mut self, to_remove_alias: Vec<String>, to_remove_vars: Vec<String>) {
        for var in to_remove_alias.iter() {
            self.aliases.remove(var);
        }
        for var in to_remove_vars.iter() {
            self.derived_vars.remove(var);
        }
    }

    fn add_type_bounds(&mut self, type_bounds: &[(Expr, DataType)]) {
        for (var, ty_bound) in type_bounds.iter() {
            let Expr::VarId { name, loc, .. } = var else {
                self.err
                    .type_check_error(format!("{UNEXPECTED_ERR_MSG} Expected VarId type"), &None);
                continue;
            };

            if let Some(id) = self.table.lookup(name) {
                let refines_dynamic = matches!(
                    self.table.get_record(id),
                    Some(Record::Var {
                        def: Definition::CompilerDynamic,
                        ..
                    })
                );
                if !refines_dynamic {
                    self.err.type_check_error(
                        "Type bounds should only be done for dynamically defined compiler variables (e.g. argN, localN)".to_owned(),
                        &loc.clone().map(|l| l.line_col),
                    );
                    continue;
                }
            }

            self.table.put(
                name.clone(),
                Record::Var {
                    ty: ty_bound.clone(),
                    value: None,
                    def: Definition::CompilerDynamic,
                    addr: None,
                    fold_class: FoldClass::default(),
                    liveness: ValueLiveness::ProbeLocal,
                    requires: Vec::new(),
                    loc: loc.clone(),
                },
            );
        }
    }

    fn visit_type_utils(&mut self, for_type: &DataType, funcs: &[BoundFunction]) {
        let whamm_rec_id = self.curr_whamm.unwrap();

        let mut lib_funcs = HashMap::new();
        for BoundFunction {
            function:
                Fn {
                    def,
                    name,
                    params,
                    results,
                    body,
                    ..
                },
            ..
        } in funcs.iter()
        {
            // we only support static util funcs right now
            assert!(matches!(def, Definition::CompilerStatic));
            assert!(body.is_empty());

            let fn_name = name.name.to_string();
            let fn_rec = Record::LibFn {
                name: fn_name.clone(),
                params: params.iter().map(|(_, ty)| ty.clone()).collect(),
                results: vec![results.clone()],
                def: *def,
                addr: None,
                loc: None,
            };

            // Add fn to library
            let id = self.table.put(fn_name.clone(), fn_rec);
            lib_funcs.insert(fn_name.clone(), id);
        }

        let lib_id = self.table.put(
            for_type.to_string(),
            Record::Library {
                mem_id: Default::default(),
                fns: lib_funcs,
            },
        );

        // add libfuncs rec to Whamm record
        let Record::Whamm { type_utils, .. } = self.table.get_record_mut(whamm_rec_id).unwrap()
        else {
            unreachable!("{} Wrong record type", UNEXPECTED_ERR_MSG);
        };
        type_utils.insert(for_type.clone(), lib_id);
    }

    fn visit_container_body(&mut self, container: &mut Group) {
        container.fns.iter_mut().for_each(|f| self.visit_fn(f));

        container.global_stmts.iter_mut().for_each(|stmt| {
            if let Statement::VarDecl {
                ty,
                name,
                modifiers,
                ..
            } = stmt
            {
                // `frame` vars function locals, not module globals
                if !modifiers.is_frame {
                    container.globals.insert(
                        name.clone(),
                        Global {
                            def: Definition::User,
                            report: modifiers.is_report,
                            ty: ty.clone(),
                            value: None,
                        },
                    );
                }
            }
            self.visit_stmt(stmt)
        });

        container
            .providers
            .iter_mut()
            .for_each(|(_name, provider)| self.visit_provider(provider));

        for nested in container.groups.iter_mut() {
            self.visit_group(nested);
        }
    }
}

impl WhammVisitorMut<()> for SymbolTableBuilder<'_, '_> {
    fn visit_whamm(&mut self, whamm: &mut Whamm) {
        let name: String = "whamm".to_string();
        self.table
            .set_curr_scope_info(name.clone(), ScopeType::Whamm);

        // add whamm record
        let whamm_rec = Record::Whamm {
            fns: vec![],
            globals: vec![],
            type_utils: HashMap::new(),
            scripts: vec![],
        };

        // Add whamm to scope
        let id = self.table.put(name.clone(), whamm_rec);

        self.curr_whamm = Some(id);

        // visit fns
        whamm.fns.iter_mut().for_each(
            |BoundFunction {
                 function, req_args, ..
             }| {
                self.req_args = req_args.clone();
                self.visit_fn(function)
            },
        );

        // visit bound vars
        _ = self.visit_bound_vars(&whamm.bound_vars);

        // visit type utils
        self.visit_type_utils(&DataType::Str, &whamm.utils_strings);
        self.visit_type_utils(&DataType::Bytes, &whamm.utils_bytes);

        // visit scripts
        whamm
            .scripts
            .iter_mut()
            .for_each(|script| self.visit_script(script));

        self.aliases.clear();
        self.derived_vars.clear();
        self.curr_whamm = None;
    }

    fn visit_script(&mut self, script: &mut Script) {
        // A script is just the root group (`add_script` opens the script scope).
        self.add_script(script);
        self.visit_container_body(script);
        self.table.exit_scope();
        self.curr_script = None;
    }

    fn visit_group(&mut self, group: &mut Group) {
        self.table.add_and_enter_new_scope();
        // scope id doubles as a guaranteed-unique sibling name
        let name = format!("group{}", self.table.curr_scope_id());
        self.table.set_curr_scope_info(name, ScopeType::Group);
        group.scope_id = self.table.curr_scope_id();

        // group globals/fns ride the enclosing script record (emit-side bookkeeping)
        if let Some(script_rec) = self.curr_script {
            self.table.curr_rec = script_rec;
        }

        self.visit_container_body(group);

        self.table.exit_scope();
    }

    fn visit_provider(&mut self, provider: &mut Provider) {
        self.add_provider(provider);
        provider
            .def
            .bound_fns
            .iter_mut()
            .for_each(|BoundFunc { func, req_args, .. }| {
                self.req_args = req_args.clone();
                self.visit_fn(func);
            });
        let (to_remove_alias, to_remove_vars) = self.visit_bound_vars(&provider.def.bound_vars);

        provider
            .packages
            .iter_mut()
            .for_each(|(_, package)| self.visit_package(package));

        self.remove_bound_data(to_remove_alias, to_remove_vars);

        self.table.exit_scope();
        self.curr_provider = None;
    }

    fn visit_package(&mut self, package: &mut Package) {
        self.add_package(package);
        package
            .def
            .bound_fns
            .iter_mut()
            .for_each(|BoundFunc { func, req_args, .. }| {
                self.req_args = req_args.clone();
                self.visit_fn(func);
            });
        let (to_remove_alias, to_remove_vars) = self.visit_bound_vars(&package.def.bound_vars);

        package
            .events
            .iter_mut()
            .for_each(|(_, event)| self.visit_event(event));

        self.remove_bound_data(to_remove_alias, to_remove_vars);
        self.table.exit_scope();
        self.curr_package = None;
    }

    fn visit_event(&mut self, event: &mut Event) {
        if !self.add_event(event) {
            // The event was not added
            return;
        }
        event
            .def
            .bound_fns
            .iter_mut()
            .for_each(|BoundFunc { func, req_args, .. }| {
                self.req_args = req_args.clone();
                self.visit_fn(func);
            });
        let (to_remove_alias, to_remove_vars) = self.visit_bound_vars(&event.def.bound_vars);

        // visit probe_map
        event.probes.values_mut().for_each(|probes| {
            probes.iter_mut().for_each(|probe| {
                self.visit_probe(probe);
            });
        });

        self.remove_bound_data(to_remove_alias, to_remove_vars);
        self.table.exit_scope();
        self.curr_event = None;
    }

    fn visit_probe(&mut self, probe: &mut Probe) {
        self.add_probe(probe);
        probe
            .def
            .bound_fns
            .iter_mut()
            .for_each(|BoundFunc { func, req_args, .. }| {
                self.req_args = req_args.clone();
                self.visit_fn(func);
            });
        let (to_remove_alias, to_remove_vars) = self.visit_bound_vars(&probe.def.bound_vars);

        // Refine dynamic bound-var types (argN/localN) for THIS probe (no clobbering siblings)
        self.add_type_bounds(&probe.type_bounds);

        // Will not visit predicate/body at this stage
        // visit the predicate/body to handle aliases and derived variables!
        if let Some(predicate) = &mut probe.predicate {
            self.visit_expr(predicate);
        }

        // Add the derived variables as new variables at the top of the probe body!
        if let Some(body) = &mut probe.body {
            self.visit_block(body);

            for (var, (ty, expr)) in self.derived_vars.iter() {
                if self.used_derived_vars.contains(var) {
                    // Only define a derived variable if it's used!
                    body.stmts.insert(
                        0,
                        Statement::VarDecl {
                            name: var.clone(),
                            ty: ty.clone(),
                            definition: Definition::CompilerDerived,
                            modifiers: DeclModifiers::default(),
                            init: None,
                            loc: None,
                        },
                    );
                    body.stmts.insert(
                        1,
                        Statement::Assign {
                            var_id: Expr::VarId {
                                definition: Definition::CompilerDerived,
                                name: var.clone(),
                                loc: None,
                            },
                            expr: expr.clone(),
                            loc: None,
                        },
                    );
                }
            }
        }

        self.remove_bound_data(to_remove_alias, to_remove_vars);
        self.used_derived_vars.clear();
        self.table.exit_scope(); // exit the probe scope
        self.table.exit_scope(); // exit the mode scope
        self.curr_probe = None;
    }

    fn visit_fn(&mut self, f: &mut Fn) {
        self.add_fn(f);
        // Will not visit predicate/body at this stage
        self.table.exit_scope();
        self.curr_fn = None;
    }

    fn visit_formal_param(&mut self, param: &mut (Expr, DataType)) {
        self.add_param(&param.0, &param.1);
    }

    fn visit_block(&mut self, block: &mut Block) {
        traverse_block_mut(self, block);
    }

    fn visit_stmt(&mut self, stmt: &mut Statement) {
        if self.curr_provider.is_none()
            && self.curr_package.is_none()
            && self.curr_event.is_none()
            && self.curr_probe.is_none()
        {
            // in the global scope!

            match stmt {
                Statement::LibImport { lib_name, loc, .. } => {
                    self.add_user_lib(lib_name, loc);
                }
                Statement::VarDecl {
                    ty,
                    name,
                    definition,
                    modifiers,
                    loc,
                    ..
                } => {
                    let liveness = if modifiers.is_frame {
                        ValueLiveness::Frame
                    } else {
                        ValueLiveness::Persistent
                    };
                    // Add symbol to table
                    self.add_global(
                        ty.clone(),
                        name.clone(),
                        None,
                        *definition,
                        Vec::new(),
                        loc.clone(),
                        liveness,
                    );
                }
                _ => {}
            }
        } else {
            // in a probe, we just want to handle aliases and derived variables in this case
            // so we only will visit statements that may contain an expression to handle
            match stmt {
                Statement::Assign { expr, .. } => {
                    self.visit_expr(expr);
                }
                Statement::SetMap { map, key, val, .. } => {
                    // resolve alias for the map name
                    if let Some(alias) = self.aliases.get(map.as_str()) {
                        *map = alias.clone();
                    } else if self.derived_vars.contains_key(map.as_str()) {
                        self.used_derived_vars.insert(map.clone());
                    }
                    self.visit_expr(key);
                    self.visit_expr(val);
                }
                Statement::Expr { expr, .. } => {
                    self.visit_expr(expr);
                }
                Statement::Return { expr, .. } => {
                    self.visit_expr(expr);
                }
                Statement::If {
                    cond, conseq, alt, ..
                } => {
                    self.visit_expr(cond);
                    self.visit_block(conseq);
                    self.visit_block(alt);
                }
                Statement::VarDecl { init, .. } => {
                    // Visit the init expression so that any derived or aliased
                    // variables it references are recorded in `used_derived_vars`.
                    // This ensures the derived var gets injected into the probe
                    // scope before the type-checker runs, which lets the verifier
                    // produce the correct "cannot use probe-local state" error
                    // (verifier.rs:613) rather than a confusing "not found" error.
                    if let Some(init_expr) = init {
                        self.visit_expr(init_expr);
                    }
                }
                Statement::Scope {
                    block, scope_id, ..
                } => {
                    // A bare `{ }` block opens a nested lexical scope
                    self.table.add_and_enter_new_scope();
                    let name = format!("block{}", self.table.curr_scope_id());
                    self.table.set_curr_scope_info(name, ScopeType::Group);
                    *scope_id = self.table.curr_scope_id();
                    self.visit_block(block);
                    self.table.exit_scope();
                }
                _ => self.err.add_internal_error(
                    &format!("Should already be handled: {stmt:?}"),
                    stmt.loc(),
                ),
            }
        }
    }

    fn visit_stmt_global(&mut self, stmt: &mut Statement) {
        match stmt {
            Statement::LibImport { .. } => {}
            _ => self.visit_stmt(stmt),
        }
    }

    fn visit_expr(&mut self, expr: &mut Expr) {
        match expr {
            Expr::VarId { name, .. } => {
                // see if this is an alias or derived var!
                if let Some(alias) = self.aliases.get(name) {
                    *name = alias.clone();
                } else if self.derived_vars.contains_key(name) {
                    self.used_derived_vars.insert(name.clone());
                }
            }
            Expr::MapGet { map, key, .. } => {
                if let Some(alias) = self.aliases.get(map.as_str()) {
                    *map = alias.clone();
                } else if self.derived_vars.contains_key(map.as_str()) {
                    self.used_derived_vars.insert(map.clone());
                }
                self.visit_expr(key);
            }
            _ => {
                traverse_expr_mut(self, expr);
            }
        }
    }

    fn visit_value(&mut self, val: &mut Value) {
        if let Value::Tuple { vals, .. } = val {
            for v in vals.iter_mut() {
                self.visit_expr(v);
            }
        }
    }
}
