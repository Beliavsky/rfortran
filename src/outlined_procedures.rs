// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Beliavsky
// See LICENSE-MIT in the repository root.

//! Module subroutines with assumed-shape array dummies or CHARACTER scalar
//! dummies are specialized at each call site, so a large subroutine called
//! from many places, directly or through other such subroutines, was copied
//! into every caller. Its statements now run once, in an outlined subroutine
//! that has the other dummies: the array and CHARACTER dummies are copied in
//! to module variables, which the outlined body uses in their place, and
//! copied back when the body may define them. Only that copy-in and copy-out
//! wrapper is specialized at each call. Fortran allows a dummy that is not a
//! POINTER to be associated by copy-in and copy-out.
//!
//! * An ALLOCATABLE array dummy moves its allocation to the module variable
//!   and back with MOVE_ALLOC; an INTENT(IN) one is copied.
//! * An OPTIONAL dummy that is absent is not copied. PRESENT reads a flag
//!   set by the wrapper, and a statement that passes the dummy on to another
//!   procedure runs with it when it is present and without it otherwise.
//!
//! A subroutine is outlined when every array dummy is assumed-shape, no
//! dummy is a POINTER, a VALUE or a CHARACTER array, and it is not ELEMENTAL,
//! PURE or recursive and has no internal procedures. Other subroutines keep
//! their specialization. RFORT_NO_OUTLINE=1 turns outlining off, and
//! RFORT_OUTLINE_REPORT=1 lists the decision for each module subroutine.
use crate::ast::{Expr, Program, Stmt, TypeSpec};
use crate::procedure_arguments::{children, expressions, visit_expr};
use std::collections::{HashMap, HashSet};

const MARK: &str = "outlined__";

fn id(n: &str) -> Expr {
    Expr::Ident(n.into())
}

fn call(name: &str, args: Vec<Expr>) -> Stmt {
    Stmt::CallSub { name: name.into(), args }
}

fn guarded(cond: Expr, body: Vec<Stmt>) -> Vec<Stmt> {
    if body.is_empty() { vec![] } else { vec![Stmt::If { cond, then_body: body, else_body: None }] }
}

/// How a dummy is outlined.
enum Dummy {
    /// Copied to a module variable declared by these statements.
    Copied { global: String, rank: usize, declaration: Vec<Stmt>, optional: bool, allocatable: bool },
    /// Passed on to the outlined subroutine.
    Passed,
}

fn attributes(body: &[Stmt], name: &str) -> Vec<String> {
    let mut out = vec![];
    for s in body {
        match s {
            Stmt::DummyIntent { name: n, intent } if n == name => out.push(intent.clone()),
            Stmt::DerivedDecl { names, attributes, .. } if names.iter().any(|n| n == name) => out.extend(attributes.iter().cloned()),
            _ => {}
        }
    }
    out
}

fn assumed_shape(dims: &[Expr]) -> bool {
    !dims.is_empty() && dims.iter().all(|d| matches!(d, Expr::Ident(n) if n == "@deferred_extent"))
}

/// How each dummy of the subroutine is outlined, or None to keep it as it is.
fn plan(name: &str, params: &[String], body: &[Stmt]) -> Option<Vec<Dummy>> {
    let mut plan = vec![];
    let mut copied = 0;
    for p in params {
        let attributes = attributes(body, p);
        let has = |a: &str| attributes.iter().any(|x| x == a);
        if has("pointer") || has("value") {
            return None;
        }
        let (optional, allocatable, target) = (has("optional"), has("allocatable"), has("target"));
        let mut found = None;
        for s in body {
            match s {
                Stmt::ArrayDecl { kind, name: n, dims } if n == p => found = Some((Some(kind.clone()), None, dims.clone())),
                Stmt::VarDecl { kind, names } if names.contains(p) => found = Some((Some(kind.clone()), None, vec![])),
                Stmt::DerivedDecl { type_name, names, polymorphic, dims, .. } if names.contains(p) => {
                    if *polymorphic {
                        return None;
                    }
                    found = Some((None, Some(type_name.clone()), dims.clone()));
                }
                Stmt::InitializedDecl { entities, .. } if entities.iter().any(|(n, _)| n == p) => return None,
                _ => {}
            }
        }
        // An undeclared dummy is implicitly typed and scalar.
        let Some((kind, type_name, dims)) = found else {
            plan.push(Dummy::Passed);
            continue;
        };
        let character = matches!(kind, Some(TypeSpec::Character(_) | TypeSpec::CharacterAssumed | TypeSpec::CharacterLength(_)));
        if !dims.is_empty() {
            if !assumed_shape(&dims) || character {
                return None;
            }
        } else if !character {
            plan.push(Dummy::Passed);
            continue;
        } else if allocatable || target || matches!(kind, Some(TypeSpec::CharacterLength(_))) {
            return None;
        }
        let global = format!("{MARK}{name}__{p}");
        let mut declaration = vec![];
        match (kind, type_name) {
            (Some(kind), None) if dims.is_empty() => {
                // A CHARACTER scalar has the length of its actual.
                let kind = match kind {
                    TypeSpec::CharacterAssumed => {
                        declaration.push(Stmt::DummyIntent { name: global.clone(), intent: "allocatable".into() });
                        crate::ast::character_length(id("@deferred_character"))
                    }
                    k => k,
                };
                declaration.push(Stmt::VarDecl { kind, names: vec![global.clone()] });
            }
            (Some(kind), None) => {
                declaration.push(Stmt::DummyIntent { name: global.clone(), intent: "allocatable".into() });
                if target {
                    declaration.push(Stmt::DummyIntent { name: global.clone(), intent: "target".into() });
                }
                declaration.push(Stmt::ArrayDecl { kind, name: global.clone(), dims: dims.clone() });
            }
            (None, Some(type_name)) => {
                let mut attributes = vec!["allocatable".to_string()];
                if target {
                    attributes.push("target".into());
                }
                declaration.push(Stmt::DerivedDecl { type_name, names: vec![global.clone()], attributes, polymorphic: false, dims: dims.clone() });
            }
            _ => return None,
        }
        if optional {
            declaration.push(Stmt::VarDecl { kind: TypeSpec::Logical, names: vec![format!("{global}__present")] });
        }
        copied += 1;
        plan.push(Dummy::Copied { global, rank: dims.len(), declaration, optional, allocatable });
    }
    (copied > 0).then_some(plan)
}

fn keyword(e: &Expr) -> bool {
    matches!(e, Expr::Call(tag, _) if tag.starts_with("@keyword:"))
}

/// Whether an actual argument is the dummy `p`, positionally or by keyword.
fn passes(e: &Expr, p: &str) -> bool {
    match e {
        Expr::Ident(n) => n == p,
        Expr::Call(tag, a) if tag.starts_with("@keyword:") => a.len() == 1 && matches!(&a[0], Expr::Ident(n) if n == p),
        _ => false,
    }
}

/// The dummy names of each procedure, with whether each is OPTIONAL, and of
/// each generic name whose specific procedures all have the same dummies;
/// None when they differ.
type Dummies = HashMap<String, Option<Vec<(String, bool)>>>;

/// The dummy that receives argument `i` of `args` in a call of `callee`:
/// its name and whether it is OPTIONAL, when known.
fn receiver(callee: &str, args: &[Expr], i: usize, dummies: &Dummies) -> Option<(String, bool)> {
    let names = dummies.get(&callee.to_ascii_lowercase())?.as_ref()?;
    match &args[i] {
        Expr::Call(tag, _) if tag.starts_with("@keyword:") => {
            let k = tag["@keyword:".len()..].to_ascii_lowercase();
            names.iter().find(|(n, _)| *n == k).cloned()
        }
        _ => names.get(i).cloned(),
    }
}

/// Whether argument `i` may be omitted when `p` is absent: false when the
/// callee's dummy is not OPTIONAL, since `p` must then be present.
fn omissible(callee: &str, args: &[Expr], i: usize, p: &str, dummies: &Dummies) -> bool {
    passes(&args[i], p) && receiver(callee, args, i, dummies).is_none_or(|(_, optional)| optional)
}

/// Omit the actual argument `p`. Positional arguments after it are passed by
/// keyword, which needs the dummy names of `callee`.
fn omit(callee: &str, args: &mut Vec<Expr>, p: &str, dummies: &Dummies) -> bool {
    while let Some(i) = (0..args.len()).find(|&i| omissible(callee, args, i, p, dummies)) {
        if !keyword(&args[i]) && args[i + 1..].iter().any(|a| !keyword(a)) {
            let Some(Some(names)) = dummies.get(&callee.to_ascii_lowercase()) else { return false };
            for (j, a) in args.iter_mut().enumerate().skip(i + 1) {
                if !keyword(a) {
                    let Some((name, _)) = names.get(j) else { return false };
                    *a = Expr::Call(format!("@keyword:{name}"), vec![a.clone()]);
                }
            }
        }
        args.remove(i);
    }
    true
}

fn procedure(name: &str, procedures: &Dummies) -> bool {
    !name.starts_with('@') && procedures.contains_key(&name.to_ascii_lowercase())
}

/// Whether a statement passes `p` on to an OPTIONAL dummy, in its own
/// expressions.
fn passes_on(s: &mut Stmt, p: &str, procedures: &Dummies) -> bool {
    if let Stmt::CallSub { name, args } = s {
        if !name.starts_with('@') && (0..args.len()).any(|i| omissible(name, args, i, p, procedures)) {
            return true;
        }
    }
    let mut found = false;
    for e in expressions(s) {
        visit_expr(e, &mut |e| {
            if let Expr::Call(n, a) = e {
                found |= procedure(n, procedures) && (0..a.len()).any(|i| omissible(n, a, i, p, procedures));
            }
        });
    }
    found
}

/// The statement with `p` omitted from the calls that pass it.
fn without(s: &Stmt, p: &str, procedures: &Dummies) -> Option<Stmt> {
    let mut s = s.clone();
    let mut ok = true;
    if let Stmt::CallSub { name, args } = &mut s {
        if !name.starts_with('@') {
            ok &= omit(name, args, p, procedures);
        }
    }
    for e in expressions(&mut s) {
        visit_expr(e, &mut |e| {
            if let Expr::Call(n, a) = e {
                if procedure(n, procedures) {
                    ok &= omit(n, a, p, procedures);
                }
            }
        });
    }
    ok.then_some(s)
}

/// Whether `cond` is true only when `p` is present.
fn requires_present(cond: &Expr, p: &str) -> bool {
    match cond {
        Expr::Call(n, a) => n == "present" && a.len() == 1 && matches!(&a[0], Expr::Ident(x) if x == p),
        Expr::Bin(crate::ast::BinOp::And, a, b) => requires_present(a, p) || requires_present(b, p),
        _ => false,
    }
}

/// A statement that passes the OPTIONAL dummy `p` on runs with it when it is
/// present and without it otherwise; false when it cannot be omitted. Code
/// that runs only when `p` is present is left as it is.
fn optional_uses(body: &mut [Stmt], p: &str, flag: &str, procedures: &Dummies, present: bool) -> bool {
    for s in body.iter_mut() {
        if let Stmt::If { cond, then_body, else_body } = s {
            let inner = present || requires_present(cond, p);
            let negated = matches!(cond, Expr::Un(crate::ast::UnOp::Not, x) if requires_present(x, p));
            if !optional_uses(then_body, p, flag, procedures, inner)
                || !else_body.as_mut().is_none_or(|b| optional_uses(b, p, flag, procedures, present || negated)) {
                return false;
            }
        } else {
            for b in children(s) {
                if !optional_uses(b, p, flag, procedures, present) {
                    return false;
                }
            }
        }
        if !present && passes_on(s, p, procedures) {
            let Some(absent) = without(s, p, procedures) else { return false };
            *s = Stmt::If { cond: id(flag), then_body: vec![s.clone()], else_body: Some(vec![absent]) };
        }
    }
    true
}

fn replace_present(body: &mut [Stmt], p: &str, flag: &str) {
    for s in body.iter_mut() {
        for e in expressions(s) {
            visit_expr(e, &mut |e| {
                if matches!(e, Expr::Call(n, a) if n == "present" && a.len() == 1 && matches!(&a[0], Expr::Ident(x) if x == p)) {
                    *e = id(flag);
                }
            });
        }
        for b in children(s) {
            replace_present(b, p, flag);
        }
    }
}

/// Procedures called from each procedure, by name.
fn calls(body: &[Stmt], out: &mut HashSet<String>) {
    for s in body {
        let mut s = s.clone();
        if let Stmt::CallSub { name, .. } = &s {
            out.insert(name.to_ascii_lowercase());
        }
        for e in expressions(&mut s) {
            visit_expr(e, &mut |e| {
                if let Expr::Call(n, _) = e {
                    out.insert(n.to_ascii_lowercase());
                }
            });
        }
        for b in children(&mut s) {
            calls(b, out);
        }
    }
}

/// The procedures each procedure calls by name. Without resolved generic
/// calls, a call through a generic name may reach any of its specifics.
fn graph(body: &[Stmt], out: &mut HashMap<String, HashSet<String>>) {
    for s in body {
        match s {
            Stmt::Subroutine { name, body, .. } | Stmt::Function { name, body, .. } => {
                calls(body, out.entry(name.to_ascii_lowercase()).or_default());
                graph(body, out);
            }
            Stmt::GenericInterface { name, procedures, .. } => {
                out.entry(name.to_ascii_lowercase()).or_default().extend(procedures.iter().map(|p| p.to_ascii_lowercase()));
            }
            Stmt::Module { body, .. } => graph(body, out),
            _ => {}
        }
    }
}

/// Whether `name` can call itself: a recursive subroutine needs its own
/// storage for each activation.
fn recursive(name: &str, graph: &HashMap<String, HashSet<String>>) -> bool {
    let start = name.to_ascii_lowercase();
    let mut seen = HashSet::new();
    let mut stack: Vec<&String> = graph.get(&start).into_iter().flatten().collect();
    while let Some(n) = stack.pop() {
        if *n == start {
            return true;
        }
        if seen.insert(n.clone()) {
            stack.extend(graph.get(n).into_iter().flatten());
        }
    }
    false
}

fn specification(s: &Stmt) -> bool {
    matches!(s, Stmt::SourceLocation(_) | Stmt::VarDecl { .. } | Stmt::ArrayDecl { .. } | Stmt::InitializedDecl { .. }
        | Stmt::DummyIntent { .. } | Stmt::Implicit(_) | Stmt::Use { .. } | Stmt::DerivedDecl { .. }
        | Stmt::DerivedType { .. } | Stmt::Accessibility { .. } | Stmt::GenericInterface { .. }
        | Stmt::OperatorInterface { .. })
}

/// Whether the declaration names one of `names`.
fn declares(s: &Stmt, names: &HashSet<&String>) -> bool {
    match s {
        Stmt::VarDecl { names: n, .. } | Stmt::DerivedDecl { names: n, .. } => n.iter().any(|n| names.contains(n)),
        Stmt::ArrayDecl { name, .. } | Stmt::DummyIntent { name, .. } => names.contains(name),
        _ => false,
    }
}

/// The names that declarations refer to in kinds, lengths and bounds.
fn referenced<'a>(declarations: impl Iterator<Item = &'a Stmt>) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut note = |e: &Expr| {
        let mut e = e.clone();
        visit_expr(&mut e, &mut |e| {
            if let Expr::Ident(n) | Expr::Call(n, _) = e {
                out.insert(n.to_ascii_lowercase());
            }
        });
    };
    for s in declarations {
        let (kind, dims) = match s {
            Stmt::ArrayDecl { kind, dims, .. } => (Some(kind), &dims[..]),
            Stmt::VarDecl { kind, .. } => (Some(kind), &[][..]),
            Stmt::DerivedDecl { dims, .. } => (None, &dims[..]),
            _ => continue,
        };
        for d in dims {
            note(d);
        }
        match kind {
            Some(TypeSpec::IntegerKind(k) | TypeSpec::RealKind(k) | TypeSpec::Complex(k) | TypeSpec::LogicalKind(k)) => {
                note(&id(k));
            }
            Some(TypeSpec::CharacterLength(e)) => note(e),
            _ => {}
        }
    }
    out
}

/// The copy-in and copy-out statements of a dummy outlined to `global`.
fn copies(p: &str, global: &str, rank: usize, declaration: &[Stmt], allocatable: bool, body: &[Stmt]) -> (Vec<Stmt>, Vec<Stmt>) {
    let attributes = attributes(body, p);
    let input = attributes.iter().any(|a| a == "intent(in)");
    let output = attributes.iter().any(|a| a == "intent(out)");
    let inout = attributes.iter().any(|a| a == "intent(inout)");
    let defined = !input && (output || inout || crate::external_calls::defines(body, p));
    let allocated = |n: &str| Expr::Call("allocated".into(), vec![id(n)]);
    let assign = |name: &str, value: Expr| Stmt::Assign { name: name.into(), value };
    // An actual may have elements that were never set, which the copy does
    // not reference: it is not checked, and carries their definedness.
    let copy = |to: &str, from: &str| {
        let mut out = vec![
            call(crate::initialized::UNCHECKED_BEGIN, vec![]),
            assign(to, id(from)),
            call(crate::initialized::UNCHECKED_END, vec![]),
        ];
        // Records, whose CHARACTER components keep no element flags, count
        // as defined after the copy.
        let numeric = declaration.iter().any(|s| matches!(s, Stmt::ArrayDecl { kind, .. }
            if !matches!(kind, TypeSpec::Character(_) | TypeSpec::CharacterAssumed | TypeSpec::CharacterLength(_))));
        if rank > 0 && numeric {
            out.push(call(crate::initialized::COPY_INITIALIZATION, vec![id(to), id(from)]));
        }
        out
    };
    let (mut copy_in, mut copy_out) = (vec![], vec![]);
    if allocatable {
        // The allocation moves to the module variable and back.
        if input {
            copy_in.extend(guarded(allocated(p), copy(global, p)));
            copy_out.extend(guarded(allocated(global), vec![call("@deallocate", vec![id(global)])]));
        } else {
            let entry = if output { call("@deallocate", vec![id(p)]) } else { call("move_alloc", vec![id(p), id(global)]) };
            copy_in.extend(guarded(allocated(p), vec![entry]));
            copy_out.extend(guarded(allocated(global), vec![call("move_alloc", vec![id(global), id(p)])]));
        }
        return (copy_in, copy_out);
    }
    if output && rank > 0 {
        let extents = (1..=rank).map(|axis| Expr::Call("size".into(), vec![id(p), Expr::IntLit(axis.to_string())])).collect();
        copy_in.push(call("@allocate", vec![Expr::Call(global.into(), extents)]));
    } else if output {
        let blanks = Expr::Call("repeat".into(), vec![Expr::Str(" ".into()), Expr::Call("len".into(), vec![id(p)])]);
        copy_in.push(assign(global, blanks));
    } else {
        copy_in.extend(copy(global, p));
    }
    if defined {
        copy_out.extend(copy(p, global));
    }
    if declaration.iter().any(|s| matches!(s, Stmt::DerivedDecl { .. })
        || matches!(s, Stmt::DummyIntent { intent, .. } if intent == "allocatable")) {
        copy_out.push(call("@deallocate", vec![id(global)]));
    }
    (copy_in, copy_out)
}

fn collect_dummies(body: &[Stmt], out: &mut Dummies, generics: &mut Vec<(String, Vec<String>)>) {
    for s in body {
        match s {
            Stmt::Subroutine { name, params, body, .. } | Stmt::Function { name, params, body, .. } => {
                let name = name.to_ascii_lowercase();
                let params: Vec<(String, bool)> = params.iter()
                    .map(|p| (p.to_ascii_lowercase(), attributes(body, p).iter().any(|a| a == "optional")))
                    .collect();
                let entry = out.entry(name).or_insert_with(|| Some(params.clone()));
                if entry.as_ref() != Some(&params) {
                    *entry = None;
                }
                collect_dummies(body, out, generics);
            }
            Stmt::GenericInterface { name, procedures, .. } => {
                generics.push((name.to_ascii_lowercase(), procedures.iter().map(|p| p.to_ascii_lowercase()).collect()));
            }
            Stmt::Module { body, .. } => collect_dummies(body, out, generics),
            _ => {}
        }
    }
}

fn dummies(p: &Program) -> Dummies {
    let mut out = Dummies::new();
    let mut generics = vec![];
    collect_dummies(&p.body, &mut out, &mut generics);
    for (name, specifics) in generics {
        let names: Vec<Option<Vec<(String, bool)>>> = specifics.iter().map(|s| out.get(s).cloned().flatten()).collect();
        let same = names.first().cloned().flatten().filter(|first| names.iter().all(|n| n.as_ref() == Some(first)));
        out.insert(name, same);
    }
    out
}

fn outline(module_name: &str, module: &mut Vec<Stmt>, graph: &HashMap<String, HashSet<String>>, procedures: &Dummies) {
    let report = std::env::var_os("RFORT_OUTLINE_REPORT").is_some();
    let mut globals = vec![];
    let mut added = vec![];
    for s in module.iter_mut() {
        let Stmt::Subroutine { name, params, body, elemental, pure } = s else { continue };
        let reason = if *elemental {
            Some("elemental")
        } else if *pure {
            Some("pure")
        } else if name.starts_with('@') || name.starts_with(MARK) {
            Some("generated")
        } else if recursive(&format!("@module${module_name}${name}"), graph) || recursive(name, graph) {
            Some("recursive")
        } else if body.iter().any(|s| matches!(s, Stmt::Subroutine { .. } | Stmt::Function { .. })) {
            Some("internal procedures")
        } else if body.iter().any(|s| matches!(s, Stmt::CallSub { name, .. } if name == "@entry")) {
            Some("ENTRY")
        } else {
            None
        };
        let mut plan = if reason.is_some() { None } else { plan(name, params, body) };
        // The outlined body passes OPTIONAL dummies on only when present.
        let mut inner = body.clone();
        if let Some(dummies) = &plan {
            for (p, d) in params.iter().zip(dummies) {
                if let Dummy::Copied { global, optional: true, .. } = d {
                    let flag = format!("{global}__present");
                    if !optional_uses(&mut inner, p, &flag, procedures, false) {
                        plan = None;
                        break;
                    }
                    replace_present(&mut inner, p, &flag);
                }
            }
        }
        if report {
            let decision = match (reason, &plan) {
                (Some(r), _) => r,
                (None, None) => "dummies not supported",
                (None, Some(_)) => "outlined",
            };
            eprintln!("[outline] {name}: {decision}");
        }
        let Some(plan) = plan else { continue };
        let outlined = format!("{MARK}{name}");
        let (mut prefix, mut suffix) = (vec![], vec![]);
        let mut copied: HashSet<&String> = HashSet::new();
        let mut passed = vec![];
        for (p, d) in params.iter().zip(&plan) {
            let Dummy::Copied { global, rank, declaration, optional, allocatable } = d else {
                passed.push(id(p));
                continue;
            };
            copied.insert(p);
            globals.extend(declaration.iter().cloned());
            let (copy_in, copy_out) = copies(p, global, *rank, declaration, *allocatable, body);
            if *optional {
                let present = Expr::Call("present".into(), vec![id(p)]);
                prefix.push(Stmt::Assign { name: format!("{global}__present"), value: present.clone() });
                prefix.extend(guarded(present.clone(), copy_in));
                suffix.extend(guarded(present, copy_out));
            } else {
                prefix.extend(copy_in);
                suffix.extend(copy_out);
            }
        }
        // The wrapper keeps the declarations of the dummies and the
        // specification statements they may need: USE, IMPLICIT and named
        // constants. The outlined body declares the dummies it still has.
        let all: HashSet<&String> = params.iter().collect();
        let needed = referenced(body.iter().filter(|st| declares(st, &all)));
        let mut wrapper: Vec<Stmt> = body.iter().take_while(|s| specification(s)).filter(|st| match st {
            Stmt::Use { .. } | Stmt::Implicit(_) | Stmt::SourceLocation(_) | Stmt::DerivedType { .. } => true,
            Stmt::InitializedDecl { attributes, entities, .. } => attributes.iter().any(|a| a == "parameter")
                && entities.iter().any(|(n, _)| needed.contains(&n.to_ascii_lowercase())),
            _ => declares(st, &all),
        }).cloned().collect();
        inner.retain(|st| !declares(st, &copied));
        for (p, d) in params.iter().zip(&plan) {
            if let Dummy::Copied { global, .. } = d {
                crate::block_scopes::rename(&mut inner, p, global);
            }
        }
        // A recursive call would overwrite the copies of the active call.
        let active = format!("{outlined}__active");
        globals.push(Stmt::InitializedDecl { kind: TypeSpec::Logical, attributes: vec![], entities: vec![(active.clone(), Some(Expr::Logical(false)))] });
        let message = format!("recursive call of `{name}`, whose array or CHARACTER dummies are copied, is not supported");
        wrapper.extend(guarded(id(&active), vec![call("@error_stop", vec![Expr::Str(message)])]));
        wrapper.push(Stmt::Assign { name: active.clone(), value: Expr::Logical(true) });
        wrapper.extend(prefix);
        wrapper.push(call(&outlined, passed));
        wrapper.extend(suffix);
        wrapper.push(Stmt::Assign { name: active, value: Expr::Logical(false) });
        *body = wrapper;
        let params = params.iter().zip(&plan).filter(|(_, d)| matches!(d, Dummy::Passed)).map(|(p, _)| p.clone()).collect();
        added.push(Stmt::Subroutine { name: outlined, params, body: inner, elemental: false, pure: false });
    }
    if globals.is_empty() {
        return;
    }
    // Only the module's own wrappers use these, so other program units do not
    // import them: every scope that uses the module would otherwise carry them.
    let mut private: Vec<String> = added.iter().filter_map(|s| match s {
        Stmt::Subroutine { name, .. } => Some(name.clone()),
        _ => None,
    }).collect();
    for s in &globals {
        match s {
            Stmt::VarDecl { names, .. } | Stmt::DerivedDecl { names, .. } => private.extend(names.iter().cloned()),
            Stmt::ArrayDecl { name, .. } => private.push(name.clone()),
            Stmt::InitializedDecl { entities, .. } => private.extend(entities.iter().map(|(n, _)| n.clone())),
            _ => {}
        }
    }
    private.sort();
    private.dedup();
    globals.push(Stmt::Accessibility { public: false, names: private });
    let first = module.iter().position(|s| matches!(s, Stmt::Subroutine { .. } | Stmt::Function { .. })).unwrap_or(module.len());
    module.splice(first..first, globals);
    module.extend(added);
}

pub(crate) fn resolve(mut p: Program) -> Program {
    if std::env::var_os("RFORT_NO_OUTLINE").is_some() {
        return p;
    }
    // Recursion is found in the call graph after generic calls are resolved
    // to their specific procedures.
    let mut g = HashMap::new();
    match crate::derived::resolve(p.clone()) {
        Ok(resolved) => graph(&resolved.body, &mut g),
        Err(_) => graph(&p.body, &mut g),
    }
    if std::env::var_os("RFORT_OUTLINE_REPORT").is_some() {
        let mut edges: Vec<_> = g.iter().map(|(k, v)| { let mut v: Vec<_> = v.iter().cloned().collect(); v.sort(); format!("{k} -> {}", v.join(" ")) }).collect();
        edges.sort();
        for e in edges { eprintln!("[outline graph] {e}"); }
    }
    let procedures = dummies(&p);
    for s in &mut p.body {
        if let Stmt::Module { name, body } = s {
            outline(&name.to_ascii_lowercase(), body, &g, &procedures);
        }
    }
    p
}
