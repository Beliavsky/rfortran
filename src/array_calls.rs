// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Beliavsky
// See LICENSE-MIT in the repository root.

//! Specialize assumed-shape subroutine calls using fixed or runtime descriptors.
//! These private descriptors do not define a separate-object procedure ABI.
use crate::ast::{BinOp, Expr, Program, Stmt, TypeSpec};
use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};
type Shapes = HashMap<String, (TypeSpec, Vec<Expr>)>;
#[derive(Clone)]
struct Routine {
    elemental: bool,
    params: Vec<String>,
    body: Vec<Stmt>,
}

// Scalar element dummies alias their original storage during array-call
// expansion. In particular, parent and dynamic views of one record must not
// acquire independent copy-in/copy-out temporaries.
fn bind_scalar_views(body:&mut Vec<Stmt>, views:&HashMap<String,Expr>)->Result<()> {
    if views.is_empty() {return Ok(());}
    body.retain(|s|!matches!(s,Stmt::DummyIntent{name,..} if views.contains_key(name)));
    for s in body {
        if let Stmt::AssignIndex{name,indices,value}=s {
            if let Some(view)=views.get(name) {
                let [range]=indices.as_slice() else {bail!("scalar CHARACTER view requires one substring range");};
                let mut range=range.clone();
                if let Expr::Section{name,..}=&mut range {name.clear();}
                *s=Stmt::CallSub{name:"@array_substring_assign".into(),args:vec![view.clone(),range,value.clone()]};
            }
        }
        for e in crate::procedure_arguments::expressions(s) {
            crate::procedure_arguments::visit_expr(e,&mut |e| {
                if let Expr::Section{name,..}=e {
                    if let Some(view)=views.get(name) {
                        *e=Expr::Call("@array_substring".into(),vec![view.clone(),e.clone()]);return;
                    }
                }
                if let Expr::Ident(n)=e {if let Some(view)=views.get(n) {*e=view.clone();}}
            });
        }
        if let Stmt::Assign{name,value}=s {
            if let Some(Expr::Index(array,indices))=views.get(name) {
                *s=Stmt::AssignIndex{name:array.clone(),indices:indices.clone(),value:value.clone()};
            }
        }
        if matches!(s,Stmt::Do{var,..} if views.contains_key(var)) {
            bail!("an array-element dummy used as a DO variable is not yet supported");
        }
        for b in crate::procedure_arguments::children(s) {bind_scalar_views(b,views)?;}
    }
    Ok(())
}

/// A rank-one array dummy associated with an array element, or with a whole
/// array of another rank (sequence association): its element `j` is the
/// element of `array` that is `offset + j - lower` places after the first in
/// array element order.
struct SequenceView {
    array: String,
    lowers: Vec<Expr>,
    extents: Vec<Expr>,
    offset: Expr,
    lower: Expr,
}

/// The lower bounds and extents of an array actual, the last extent being
/// unknown for an assumed-size array.
fn sequence_axes(name: &str, shapes: &Shapes) -> Option<(Vec<Expr>, Vec<Expr>)> {
    let one = || Expr::IntLit("1".into());
    if let Some(extents) = crate::allocatables::axes(name, shapes) {
        let lowers = crate::allocatables::lowers(name, shapes).unwrap_or_else(|| vec![one(); extents.len()]);
        return (lowers.len() == extents.len()).then_some((lowers, extents));
    }
    let (_, dims) = shapes.get(name)?;
    let last = dims.len().checked_sub(1)?;
    let mut lowers = vec![];
    let mut extents = vec![];
    for (axis, d) in dims.iter().enumerate() {
        let assumed = |e: &Expr| matches!(e, Expr::Ident(n) if n == "@assumed_extent");
        let (lower, upper) = match d {
            Expr::Call(n, a) if n == "@declared_bounds" && a.len() == 2 => (a[0].clone(), a[1].clone()),
            _ => (one(), d.clone()),
        };
        if assumed(&upper) {
            if axis != last { return None; }
            lowers.push(lower);
            extents.push(Expr::Ident("@assumed_extent".into()));
            continue;
        }
        if matches!(&upper, Expr::Ident(n) if n.starts_with('@')) { return None; }
        let extent = if matches!(&lower, Expr::IntLit(v) if v == "1") { upper } else {
            Expr::Bin(BinOp::Add, Box::new(Expr::Bin(BinOp::Sub, Box::new(upper), Box::new(lower.clone()))), Box::new(one()))
        };
        lowers.push(lower);
        extents.push(extent);
    }
    Some((lowers, extents))
}

impl SequenceView {
    /// The subscripts of the element of `array` for dummy subscript `j`.
    fn subscripts(&self, j: Expr) -> Vec<Expr> {
        let bin = |op, a: Expr, b: Expr| Expr::Bin(op, Box::new(a), Box::new(b));
        let t = bin(BinOp::Add, self.offset.clone(), bin(BinOp::Sub, j, self.lower.clone()));
        let rank = self.extents.len();
        let mut out = vec![];
        let mut stride: Option<Expr> = None;
        for axis in 0..rank {
            let quotient = match &stride { Some(s) => bin(BinOp::Div, t.clone(), s.clone()), None => t.clone() };
            let position = if axis + 1 == rank { quotient } else { Expr::Call("mod".into(), vec![quotient, self.extents[axis].clone()]) };
            out.push(bin(BinOp::Add, self.lowers[axis].clone(), position));
            stride = Some(match stride { Some(s) => bin(BinOp::Mul, s, self.extents[axis].clone()), None => self.extents[axis].clone() });
        }
        out
    }
}

/// Marks an actual whose explicit-shape dummy becomes a view of the actual's
/// storage with the dummy's own extents (sequence association).
const EXPLICIT_VIEW: &str = "@explicit_view";
/// Marks an actual already shown at run time to have its dummy's extents.
const EXPLICIT_SAME: &str = "@explicit_same";

/// The lower bound and extent of an explicit-shape dimension.
fn explicit_bounds(d: &Expr) -> (Expr, Expr) {
    let one = Expr::IntLit("1".into());
    let (lower, upper) = match d {
        Expr::Call(n, a) if n == "@declared_bounds" && a.len() == 2 => (a[0].clone(), a[1].clone()),
        _ => (one.clone(), d.clone()),
    };
    if lower == one { return (lower, upper); }
    let extent = Expr::Bin(BinOp::Add, Box::new(Expr::Bin(BinOp::Sub, Box::new(upper), Box::new(lower.clone()))), Box::new(one));
    (lower, extent)
}

/// A numeric or LOGICAL explicit-shape array dummy that a view can represent.
fn viewable_dummy(p: &str, r: &Routine) -> Option<(TypeSpec, Vec<Expr>)> {
    if r.elemental || r.body.iter().any(|s| matches!(s, Stmt::DummyIntent { name, intent } if name == p
        && matches!(intent.as_str(), "pointer" | "allocatable" | "target" | "optional" | "value"))
        || matches!(s, Stmt::CallSub { name, .. } if name == "@c_invoke")) {
        return None;
    }
    let (kind, dims) = r.body.iter().find_map(|s| match s {
        Stmt::ArrayDecl { kind, name, dims } if name == p => Some((kind.clone(), dims.clone())),
        _ => None,
    })?;
    // Generated markers such as @deferred_extent; module variables have
    // global names that the caller can use as well.
    let runtime_marker = |e: &Expr| matches!(e, Expr::Ident(n) if n.starts_with('@') && !n.starts_with("@module$"));
    let explicit = !dims.is_empty() && dims.iter().all(|d| match d {
        Expr::Call(n, a) if n == "@declared_bounds" => a.len() == 2 && !runtime_marker(&a[0]) && !runtime_marker(&a[1]),
        d => !runtime_marker(d),
    });
    (explicit && dims.len() <= crate::pointers::MAX_RANK
        && matches!(kind, TypeSpec::Integer(_) | TypeSpec::Real | TypeSpec::DoublePrecision | TypeSpec::Logical))
        .then_some((kind, dims))
}

/// Write `e`, an expression of the callee's dummies, in terms of the actuals.
fn in_caller(e: &Expr, params: &[String], args: &[Expr]) -> Option<Expr> {
    let mut e = e.clone();
    let mut missing = false;
    crate::procedure_arguments::visit_expr(&mut e, &mut |e| match e {
        Expr::Ident(n) => if let Some(i) = params.iter().position(|p| p.eq_ignore_ascii_case(n)) {
            match args.get(i) { Some(a) => *e = a.clone(), None => missing = true }
        },
        Expr::Index(n, _) | Expr::Call(n, _) => if let Some(i) = params.iter().position(|p| p.eq_ignore_ascii_case(n)) {
            match args.get(i) { Some(Expr::Ident(a)) => *n = a.clone(), _ => missing = true }
        },
        _ => {}
    });
    (!missing).then_some(e)
}

/// The declarations and module bindings that a caller needs to evaluate the
/// callee's dummy extents, as `k(m)` for a module variable `m` that the
/// caller does not otherwise use; None when it needs none.
fn extent_module_bindings(r: &Routine, shapes: &Shapes) -> Option<Vec<Stmt>> {
    let mut used = HashSet::new();
    for s in &r.body {
        if let Stmt::ArrayDecl { name, dims, .. } = s {
            if !r.params.contains(name) { continue; }
            for d in dims {
                crate::procedure_arguments::visit_expr(&mut d.clone(), &mut |e| if let Expr::Ident(n) = e { used.insert(n.clone()); });
            }
        }
    }
    let mut out = vec![];
    for s in &r.body {
        let Stmt::CallSub { name, args } = s else { continue };
        let Some(Expr::Ident(n)) = args.first() else { continue };
        if name != "@module_bind" || !used.contains(n) || r.params.contains(n) || shapes.contains_key(n) { continue; }
        let Some(kind) = r.body.iter().find_map(|d| match d {
            Stmt::VarDecl { kind, names } if names.contains(n) => Some(kind.clone()),
            _ => None,
        }) else { continue };
        out.push(Stmt::VarDecl { kind, names: vec![n.clone()] });
        out.push(s.clone());
    }
    (!out.is_empty()).then_some(out)
}

/// A call whose explicit-shape array dummies cannot all simply alias their
/// whole-array actuals: a dummy may have other extents than its actual, as in
/// `real :: x(10,10)` passed to `dst(ni,nj)`. Each such actual is marked for a
/// view of its storage. When the extents can only be compared at run time,
/// the call keeps the alias where they agree and uses the view otherwise.
fn explicit_view_call(name: &str, args: &[Expr], r: &Routine, shapes: &Shapes) -> Result<Option<Stmt>> {
    if args.iter().any(|a| matches!(a, Expr::Call(n, _) if n == EXPLICIT_VIEW || n == EXPLICIT_SAME)) { return Ok(None); }
    let bin = |op, a: Expr, b: Expr| Expr::Bin(op, Box::new(a), Box::new(b));
    let mut differ = vec![];
    let mut unknown = vec![];
    let mut conditions = vec![];
    'params: for (i, p) in r.params.iter().enumerate() {
        let Some(Expr::Ident(a)) = args.get(i) else { continue };
        let Some((kind, dims)) = viewable_dummy(p, r) else { continue };
        let Some((actual_kind, actual_dims)) = shapes.get(a) else { continue };
        if actual_dims.len() != dims.len() || !crate::pointers::same_kind(actual_kind, &kind)
            || ["@pointer:", "@borrowed_pointer:", "@heap:", "@axes:"].iter().any(|k| shapes.contains_key(&format!("{k}{a}"))) {
            continue;
        }
        let mut same = true;
        let mut known = true;
        let mut axes = vec![];
        let (mut needed, mut available) = (Some(1i64), Some(1i64));
        for (axis, (formal, actual)) in dims.iter().zip(actual_dims).enumerate() {
            // An extent that the caller cannot express keeps the alias and
            // its run-time shape check.
            let Some(formal) = in_caller(&explicit_bounds(formal).1, &r.params, args) else { continue 'params };
            let actual_extent = if matches!(actual, Expr::Ident(n) if n.starts_with('@')) { None } else { Some(explicit_bounds(actual).1) };
            let constant = |e: &Expr| crate::parameters::integer_constant(e).ok();
            needed = needed.zip(constant(&formal)).map(|(n, f)| n.saturating_mul(f.max(0)));
            available = available.zip(actual_extent.as_ref().and_then(constant)).map(|(n, a)| n.saturating_mul(a.max(0)));
            match (constant(&formal), actual_extent.as_ref().and_then(constant)) {
                (Some(f), Some(a)) => if f.max(0) != a { same = false },
                _ if actual_extent.as_ref() == Some(&formal) => {},
                _ => {
                    known = false;
                    let size = Expr::Call("size".into(), vec![Expr::Ident(a.clone()), Expr::IntLit((axis + 1).to_string())]);
                    axes.push(bin(BinOp::Eq, Expr::Call("max".into(), vec![formal, Expr::IntLit("0".into())]), size));
                }
            }
        }
        if let (Some(needed), Some(available)) = (needed, available) {
            if needed > available {
                bail!("explicit-shape dummy `{p}` of `{}` has {needed} elements, more than the {available} of its actual argument `{a}`",
                    name.rsplit('$').next().unwrap_or(name));
            }
        }
        if same && known { continue; }
        if !same { differ.push(i); } else { unknown.push(i); conditions.extend(axes); }
    }
    if differ.is_empty() && unknown.is_empty() { return Ok(None); }
    let mark = |tag: &str, e: &Expr| Expr::Call(tag.into(), vec![e.clone()]);
    let mut view = args.to_vec();
    for &i in differ.iter().chain(&unknown) { view[i] = mark(EXPLICIT_VIEW, &args[i]); }
    let view_call = Stmt::CallSub { name: name.into(), args: view };
    if unknown.is_empty() { return Ok(Some(view_call)); }
    let mut same = args.to_vec();
    for &i in &differ { same[i] = mark(EXPLICIT_VIEW, &args[i]); }
    for &i in &unknown { same[i] = mark(EXPLICIT_SAME, &args[i]); }
    let cond = conditions.into_iter().reduce(|a, b| bin(BinOp::And, a, b)).unwrap();
    Ok(Some(Stmt::If { cond, then_body: vec![Stmt::CallSub { name: name.into(), args: same }], else_body: Some(vec![view_call]) }))
}

/// A whole view passed to a user procedure passes its first element, so the
/// callee in turn receives the rest of the array (sequence association).
fn bind_sequence_actuals(name: &str, args: &mut [Expr], views: &HashMap<String, SequenceView>) {
    if name.starts_with('@') && !name.starts_with("@module$") || crate::intrinsics::purity(name).is_some() { return; }
    for a in args.iter_mut() {
        if let Expr::Ident(n) = a {
            if let Some(view) = views.get(n.as_str()) {
                *a = Expr::Index(view.array.clone(), view.subscripts(view.lower.clone()));
            }
        }
    }
}

fn bind_sequence_expression(e: &mut Expr, views: &HashMap<String, SequenceView>) -> Result<()> {
    match e {
        Expr::Call(n, args) | Expr::Index(n, args) => {
            if !views.contains_key(n.as_str()) { bind_sequence_actuals(n, args, views); }
            for a in args.iter_mut() { bind_sequence_expression(a, views)?; }
            if let Some(view) = views.get(n.as_str()) {
                let [j] = args.as_slice() else { bail!("an array dummy associated with an array element requires single subscripts"); };
                if matches!(j, Expr::Section { .. }) || matches!(j, Expr::Call(t, _) if t.starts_with("@section") || t.starts_with("@vector")) {
                    bail!("sections of an array dummy associated with an array element are not yet supported");
                }
                *e = Expr::Index(view.array.clone(), view.subscripts(j.clone()));
            }
        }
        Expr::Ident(n) | Expr::Section { name: n, .. } if views.contains_key(n.as_str()) => {
            bail!("an array dummy associated with an array element is supported only in element references");
        }
        Expr::Section { lower, upper, stride, .. } => {
            for b in [lower, upper, stride].into_iter().flatten() { bind_sequence_expression(b, views)?; }
        }
        Expr::Bin(_, a, b) => { bind_sequence_expression(a, views)?; bind_sequence_expression(b, views)?; }
        Expr::Un(_, a) => bind_sequence_expression(a, views)?,
        _ => {}
    }
    Ok(())
}

fn bind_sequence_views(body: &mut Vec<Stmt>, views: &HashMap<String, SequenceView>) -> Result<()> {
    if views.is_empty() { return Ok(()); }
    body.retain(|s| !matches!(s, Stmt::DummyIntent { name, .. } | Stmt::ArrayDecl { name, .. } if views.contains_key(name)));
    for s in body {
        if let Stmt::AssignIndex { name, indices, value } = s {
            if let Some(view) = views.get(name.as_str()) {
                for i in indices.iter_mut() { bind_sequence_expression(i, views)?; }
                bind_sequence_expression(value, views)?;
                let [j] = indices.as_slice() else { bail!("an array dummy associated with an array element requires single subscripts"); };
                *s = Stmt::AssignIndex { name: view.array.clone(), indices: view.subscripts(j.clone()), value: value.clone() };
                continue;
            }
        }
        if matches!(s, Stmt::Assign { name, .. } if views.contains_key(name.as_str())) {
            bail!("whole-array assignment to an array dummy associated with an array element is not yet supported");
        }
        if let Stmt::CallSub { name, args } = s { bind_sequence_actuals(name, args, views); }
        for e in crate::procedure_arguments::expressions(s) { bind_sequence_expression(e, views)?; }
        for b in crate::procedure_arguments::children(s) { bind_sequence_views(b, views)?; }
    }
    Ok(())
}

// A scalar reduction consumes an array without making its caller elemental.
// PARAMETER processing gives logical reductions private names and preserves
// an omitted DIM as @no_dim when MASK is supplied.
fn scalar_reduction(name: &str, args: &[Expr]) -> bool {
    matches!(name, "sum" | "product" | "minval" | "maxval" | "all" | "any" | "count"
        | "@count_default" | "@count_i8" | "@any_reduction" | "@all_reduction")
        && (args.len() == 1 || args.len() == 3 && matches!(&args[1],Expr::Call(n,_) if n=="@no_dim"))
}

fn array_actual(e: &Expr, shapes: &Shapes) -> bool {
    match e {
        Expr::Ident(name) => shapes.get(name).is_some_and(|(_,dims)|!dims.is_empty()),
        Expr::Section {..} => true,
        Expr::Un(_,a) => array_actual(a,shapes),
        Expr::Bin(_,a,b) => array_actual(a,shapes)||array_actual(b,shapes),
        Expr::Call(name,args) if !shapes.contains_key(name)
            && (matches!(name.as_str(), "size" | "dot_product")
                || scalar_reduction(name,args)
                || matches!(name.as_str(), "lbound" | "ubound") && args.len() == 2) => false,
        Expr::Call(name,args) if !shapes.contains_key(name) => {
            matches!(name.as_str(),"@array_constructor"|"@matrix_view"|"@packed_view"|"reshape"|"pack")
                || args.iter().any(|a|array_actual(a,shapes))
        }
        _ => false,
    }
}
fn runtime_actual_axes(e:&Expr,shapes:&Shapes)->Option<Vec<Expr>> {
    match e {
        Expr::Ident(n)=>crate::allocatables::axes(n,shapes),
        Expr::Bin(_,a,b)=>runtime_actual_axes(a,shapes).or_else(||runtime_actual_axes(b,shapes)),
        Expr::Un(_,a)=>runtime_actual_axes(a,shapes),
        Expr::Call(n,args) if n=="@packed_view"=>runtime_actual_axes(&args[0],shapes),
        _=>None,
    }
}
fn pointer_array_actual(e:&Expr,shapes:&Shapes)->bool {
    let pointer=|n:&str|shapes.contains_key(&format!("@pointer:{n}")) && shapes.get(n).is_some_and(|(_,dims)|!dims.is_empty());
    match e {
        Expr::Ident(n)|Expr::Section{name:n,..}=>pointer(n),
        Expr::Call(n,args)|Expr::Index(n,args)=>pointer(n)||args.iter().any(|e|pointer_array_actual(e,shapes)),
        Expr::Bin(_,a,b)=>pointer_array_actual(a,shapes)||pointer_array_actual(b,shapes),
        Expr::Un(_,a)=>pointer_array_actual(a,shapes),_=>false,
    }
}
// Expand array calls before ordinary scalar specialization. Keeping this in a
// separate function also limits the stack frame of the recursive `expand` pass.
fn elemental_array_call(name: &str, args: &[Expr], routine: &Routine, shapes: &Shapes, readonly: &HashSet<String>, serial: &mut usize, functions: &HashMap<String,TypeSpec>) -> Result<Option<Stmt>> {
    if !args.iter().any(|a|array_actual(a,shapes)) {return Ok(None);}
    if args.len()>routine.params.len() {bail!("too many arguments to `{name}`");}
    *serial+=1;
    let index=format!("@elemental_index_{serial}");
    let position=Expr::Ident(index.clone());
    let mut prefix=vec![Stmt::VarDecl {kind:TypeSpec::Integer(None),names:vec![index.clone()]}];
    let mut local=shapes.clone();
    let mut extent=None;
    let mut scalars=vec![];
    let mut before=vec![];
    let mut after=vec![];
    for (param,actual) in routine.params.iter().zip(args) {
        if crate::named_arguments::omitted(actual) {scalars.push(actual.clone());continue;}
        let intent=routine.body.iter().find_map(|s|match s {
            Stmt::DummyIntent {name,intent} if name==param && intent.starts_with("intent(")=>Some(intent.as_str()),_=>None,
        }).context("ELEMENTAL dummy requires explicit INTENT")?;
        let array=array_actual(actual,&local);
        if intent!="intent(in)" && !array {bail!("ELEMENTAL writable dummy `{param}` requires an array actual when any argument is an array");}
        if intent!="intent(in)" && matches!(actual,Expr::Ident(n)|Expr::Section {name:n,..} if readonly.contains(n)) {
            bail!("cannot pass PARAMETER or INTENT(IN) variable as writable argument `{param}`");
        }
        let (kind,value)=if array {
            if intent!="intent(in)" && !matches!(actual,Expr::Ident(_)|Expr::Section {..}) {
                bail!("ELEMENTAL writable dummy `{param}` requires a whole array or section variable");
            }
            let (value,count,kind)=if intent=="intent(in)" {
                let mut captured=actual.clone();
                let (kind,capacity,length)=crate::reductions::argument_with_elementals(&mut captured,&local,&mut prefix,serial,functions)?;
                let count=crate::parameters::integer_constant(&length).context("ELEMENTAL array calls currently require constant rank-one extents")?;
                if count!=capacity {bail!("ELEMENTAL array calls currently require constant rank-one extents");}
                for s in &prefix {match s {
                    Stmt::ArrayDecl {kind,name,dims}=>{local.insert(name.clone(),(kind.clone(),dims.clone()));},
                    Stmt::VarDecl {kind,names}=>for n in names {local.insert(n.clone(),(kind.clone(),vec![]));},_=>{}
                }}
                (crate::reductions::elemental_element(&captured,&position,&local)?.0,count,kind)
            } else {
                // An OUT section must select storage without reading its unset values.
                let (value,count,kind)=crate::reductions::elemental_element(actual,&position,&local)?;
                (value,count.context("ELEMENTAL writable argument must be an array")?,kind)
            };
            if extent.is_some_and(|n|n!=count) {bail!("ELEMENTAL array actual shapes do not conform");}
            extent=Some(count);
            (kind,value)
        } else {(scalar_actual_kind(actual,&local)?,actual.clone())};
        *serial+=1;
        let temp=format!("@elemental_actual_{serial}");
        let declaration=Stmt::VarDecl {kind,names:vec![temp.clone()]};
        if array {
            before.push(declaration);
            if intent!="intent(out)" {before.push(Stmt::Assign {name:temp.clone(),value:value.clone()});}
            if intent!="intent(in)" {
                let Expr::Index(array,indices)=value else {bail!("ELEMENTAL writable argument must identify array elements");};
                after.push(Stmt::AssignIndex {name:array,indices,value:Expr::Ident(temp.clone())});
            }
        } else {
            // Evaluate scalar input expressions once, even for a zero-size call.
            prefix.push(declaration);
            prefix.push(Stmt::Assign {name:temp.clone(),value});
        }
        scalars.push(Expr::Ident(temp));
    }
    before.push(Stmt::CallSub {name:name.into(),args:scalars});
    before.extend(after);
    prefix.push(Stmt::Do {var:index,start:Expr::IntLit("1".into()),end:Expr::IntLit(extent.unwrap().to_string()),body:vec![Stmt::Block {body:before}]});
    Ok(Some(Stmt::Block {body:prefix}))
}

/// Whether a scalar CHARACTER actual's length is known only at run time:
/// a substring with bounds that are not constant, TRIM, ADJUSTL, ADJUSTR
/// or REPEAT of such a value or of a variable, or a concatenation with such
/// an operand. `scalar_actual_kind` gives these a nominal length.
pub(crate) fn runtime_character_length(e: &Expr, shapes: &Shapes) -> bool {
    let constant = |e: &Option<Box<Expr>>| e.as_deref().is_none_or(|e| crate::parameters::integer_constant(e).is_ok());
    match e {
        Expr::Section { name, lower, upper, stride: None } if matches!(shapes.get(name), Some((TypeSpec::Character(_), dims)) if dims.is_empty()) =>
            !(constant(lower) && constant(upper)),
        Expr::Call(n, args) if matches!(n.as_str(), "trim" | "adjustl" | "adjustr") && !shapes.contains_key(n) && args.len() == 1 =>
            n == "trim" && !matches!(args[0], Expr::Str(_)) || runtime_character_length(&args[0], shapes),
        Expr::Call(n, args) if n == "repeat" && !shapes.contains_key(n) && args.len() == 2 =>
            crate::parameters::integer_constant(&args[1]).is_err() || runtime_character_length(&args[0], shapes),
        Expr::Bin(crate::ast::BinOp::Concat, a, b) => runtime_character_length(a, shapes) || runtime_character_length(b, shapes),
        _ => false,
    }
}
pub(crate) fn scalar_actual_kind(e: &Expr, shapes: &Shapes) -> Result<TypeSpec> {
    use crate::ast::BinOp;
    match e {
        Expr::Call(n,args) if crate::real_intrinsics::keys(n).is_some() && !shapes.contains_key(n) || crate::real_intrinsics::decode(n).is_some() => {
            let public=crate::real_intrinsics::decode(n).map_or(n.as_str(),|(n,_)|n);
            let kinds=args.iter().map(|arg|scalar_actual_kind(arg,shapes)).collect::<Result<Vec<_>>>()?;
            crate::real_intrinsics::result_kind(public,&kinds)
        }
        Expr::Call(n,args) if crate::intrinsics::real_predicate(n) && !shapes.contains_key(n) => {
            if args.first().is_some_and(|a|crate::reductions::elemental_element(a,&Expr::IntLit("1".into()),shapes).is_ok_and(|(_,shape,_)|shape.is_some())) {
                bail!("scalar actual argument must not be an array expression");
            }
            Ok(TypeSpec::Logical)
        },
        Expr::Call(n,args) if crate::intrinsics::integer_rounding(n) && !shapes.contains_key(n) => {
            if args.first().is_some_and(|a|crate::reductions::elemental_element(a,&Expr::IntLit("1".into()),shapes).is_ok_and(|(_,shape,_)|shape.is_some())) {
                bail!("scalar actual argument must not be an array expression");
            }
            crate::intrinsics::rounding_kind(n,args)
        },
        Expr::Ident(n) => {
            let (kind, dims) = shapes.get(n).context("scalar actual argument must be declared")?;
            if !dims.is_empty() { bail!("subroutine array actual arguments are not yet supported; pass scalar arguments"); }
            Ok(kind.clone())
        }
        Expr::IntLit(_) => Ok(TypeSpec::Integer(None)),
        Expr::Call(n,args) if n=="@integer_literal" && args.len()==2 =>
            Ok(TypeSpec::Integer(Some(u8::try_from(crate::parameters::integer_constant(&args[1])?)?))),
        Expr::RealLit(_) => Ok(TypeSpec::Real),
        Expr::Logical(_) => Ok(TypeSpec::Logical),
        Expr::Str(s) => Ok(TypeSpec::Character(Some(s.len()))),
        Expr::Un(_, a) => scalar_actual_kind(a, shapes),
        Expr::Bin(op, a, b) => {
            let a = scalar_actual_kind(a, shapes)?;
            let b = scalar_actual_kind(b, shapes)?;
            if matches!(op, BinOp::Concat) {
                if let (TypeSpec::Character(a), TypeSpec::Character(b)) = (&a, &b) {
                    return Ok(TypeSpec::Character(Some(a.unwrap_or(1) + b.unwrap_or(1))));
                }
                // A deferred-length operand gives the result a runtime length.
                if [&a, &b].iter().all(|k| matches!(k, TypeSpec::Character(_)) || crate::substrings::deferred(k)) {
                    return Ok(crate::ast::character_length(Expr::Ident("@deferred_character".into())));
                }
                bail!("CHARACTER concatenation requires CHARACTER operands");
            }
            if matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Pow) {
                Ok(if matches!(a, TypeSpec::DoublePrecision) || matches!(b, TypeSpec::DoublePrecision) {TypeSpec::DoublePrecision}
                   else if matches!(a, TypeSpec::Real) || matches!(b, TypeSpec::Real) {TypeSpec::Real} else {a})
            } else { Ok(TypeSpec::Logical) }
        }
        Expr::Index(n, args) | Expr::Call(n, args) if shapes.get(n).is_some_and(|(_,dims)| !dims.is_empty()) => {
            let (kind,dims)=&shapes[n];
            // Heap backing storage is flat; its descriptor retains source rank.
            let rank=crate::allocatables::axes(n,shapes).map_or(dims.len(),|axes|axes.len());
            if args.len()!=rank {bail!("array element actual `{n}` requires {rank} subscripts");}
            // A section subscript, as in `a(2, :)`, selects an array.
            if args.iter().any(|a|matches!(a,Expr::Section{..}) || matches!(a,Expr::Call(tag,_) if matches!(tag.as_str(),"@section_subscript"|"@vector_subscript"))) {
                bail!("scalar actual argument must not be an array section");
            }
            Ok(kind.clone())
        }
        Expr::Call(n, args) if matches!(n.as_str(), "dble" | "real" | "int") && args.len() == 1 => {
            scalar_actual_kind(&args[0], shapes)?;
            Ok(match n.as_str() { "dble" => TypeSpec::DoublePrecision, "real" => TypeSpec::Real, _ => TypeSpec::Integer(None) })
        }
        Expr::Call(n,args) if matches!(n.as_str(),"mod"|"modulo"|"sign") && args.len()==2 => {
            let a=scalar_actual_kind(&args[0],shapes)?;let b=scalar_actual_kind(&args[1],shapes)?;
            Ok(match (&a,&b) {
                (TypeSpec::Integer(x),TypeSpec::Integer(y))=>TypeSpec::Integer(Some(x.unwrap_or(4).max(y.unwrap_or(4)))),
                _=>a,
            })
        }
        // MAX and MIN of scalars, typed as the arithmetic operators type them.
        Expr::Call(n,args) if matches!(n.as_str(),"max"|"min") && !args.is_empty() && !shapes.contains_key(n) => {
            let mut kind=scalar_actual_kind(&args[0],shapes)?;
            for a in &args[1..] {
                let b=scalar_actual_kind(a,shapes)?;
                kind=match (&kind,&b) {
                    (TypeSpec::DoublePrecision,_)|(_,TypeSpec::DoublePrecision)=>TypeSpec::DoublePrecision,
                    (TypeSpec::Real,_)|(_,TypeSpec::Real)=>TypeSpec::Real,
                    _=>kind,
                };
            }
            Ok(kind)
        }
        // Scalar CHARACTER intrinsics of a scalar CHARACTER argument; the
        // length is known when the argument and count are constant.
        Expr::Call(n,args) if matches!(n.as_str(),"trim"|"adjustl"|"adjustr"|"repeat") && !shapes.contains_key(n)
            && args.len()==if n=="repeat" {2} else {1} => {
            let TypeSpec::Character(width)=scalar_actual_kind(&args[0],shapes)? else {bail!("`{n}` requires a CHARACTER argument");};
            Ok(TypeSpec::Character(match (n.as_str(),&args[0]) {
                ("adjustl"|"adjustr",_)=>width,
                ("trim",Expr::Str(s))=>Some(s.trim_end_matches(' ').len()),
                ("repeat",_)=>crate::parameters::integer_constant(&args[1]).ok().and_then(|c|usize::try_from(c).ok()).and_then(|c|width.map(|w|w*c)),
                _=>None,
            }))
        }
        Expr::Call(n,args) if shapes.contains_key(&format!("@elemental:{n}")) => {
            for arg in args {scalar_actual_kind(arg,shapes)?;}
            Ok(shapes[&format!("@elemental:{n}")].0.clone())
        },
        Expr::Call(n,args) if n=="@allocated_extent"=>scalar_actual_kind(&args[1],shapes),
        Expr::Call(n,_) if matches!(n.as_str(),"@heap_bound"|"@heap_lower_bound"|"@heap_upper_bound")=>Ok(TypeSpec::Integer(Some(8))),
        Expr::Call(n,args) if n=="size" || matches!(n.as_str(),"lbound"|"ubound") && args.len()==2=>Ok(TypeSpec::Integer(None)),
        Expr::Call(n,args) if !shapes.contains_key(n) && scalar_reduction(n,args) => {
            Ok(match n.as_str() {
                "count"|"@count_default"=>TypeSpec::Integer(None),
                "@count_i8"=>TypeSpec::Integer(Some(8)),
                "all"|"any"|"@all_reduction"|"@any_reduction"=>TypeSpec::Logical,
                _=>crate::reductions::elemental_element(&args[0],&Expr::IntLit("1".into()),shapes)?.2,
            })
        },
        Expr::Call(n,args) if n=="dot_product" && !shapes.contains_key(n) && args.len()==2 => {
            Ok(crate::reductions::elemental_element(&args[0],&Expr::IntLit("1".into()),shapes)?.2)
        },
        // A substring of a scalar CHARACTER variable, with a constant length
        // when its bounds are constant.
        Expr::Section { name, lower, upper, stride: None } if matches!(shapes.get(name), Some((TypeSpec::Character(_), dims)) if dims.is_empty()) => {
            let Some((TypeSpec::Character(length), _)) = shapes.get(name) else { unreachable!() };
            let constant = |e: &Option<Box<Expr>>, default: i64| e.as_deref().map_or(Some(default), |e| crate::parameters::integer_constant(e).ok());
            Ok(TypeSpec::Character(match (constant(lower, 1), constant(upper, length.unwrap_or(1) as i64)) {
                (Some(lo), Some(hi)) => Some(usize::try_from(hi - lo + 1).unwrap_or(0)),
                _ => None,
            }))
        }
        Expr::Section { .. } => bail!("subroutine array actual arguments are not yet supported; pass scalar arguments"),
        _ => bail!("unsupported scalar actual expression in specialized subroutine call"),
    }
}

fn rewrite(
    e: &mut Expr,
    shapes: &Shapes,
    constants: &HashMap<String, Expr>,
    absent: &HashSet<String>,
) -> Result<()> {
    if matches!(e,Expr::Ident(n) if shapes.contains_key(&format!("@pointer:{n}")) || shapes.contains_key(&format!("@target:{n}"))) { return Ok(()); }
    if let Expr::Call(n,args)=e {
        if matches!(n.as_str(),"size"|"shape"|"lbound"|"ubound"|"associated") && matches!(args.first(),Some(Expr::Ident(p)) if shapes.contains_key(&format!("@pointer:{p}"))) { return Ok(()); }
    }
    if let Expr::Call(n,args)=e {
        if matches!(n.as_str(),"allocated"|"size"|"lbound"|"ubound"|"shape"|"kind"|"len") {
            for dim in args.iter_mut().skip(1) {rewrite(dim,shapes,constants,absent)?;}
            if let Some(value)=crate::allocatables::inquiry(n,args,shapes)? {*e=value;return Ok(());}
        }
    }
    match e {
        Expr::Ident(n) => {
            if absent.contains(n) { bail!("reference to absent OPTIONAL dummy `{n}`"); }
            if let Some(v) = constants.get(n) {
                *e = v.clone();
            } else if crate::allocatables::length(n,shapes).is_some() {
                *e=crate::allocatables::view(n,shapes);
            }
        }
        Expr::Call(n,_) if n=="@packed_view" => {},
        Expr::Call(n,args) if n=="@matrix_view" => {
            if matches!(args.first(),Some(Expr::Ident(array)) if crate::allocatables::length(array,shapes).is_some_and(|e|crate::parameters::integer_constant(&e).is_err())) {
                bail!("sections of runtime-sized array dummies are not yet supported");
            }
            for e in args.iter_mut().skip(1) {rewrite(e,shapes,constants,absent)?;}
        },
        Expr::Call(n,args) if n=="allocated" => {
            if let [Expr::Ident(array)]=args.as_slice() {
                if let Some(flag)=crate::allocatables::allocated(array,shapes) {*e=flag;}
                else if let Some((_,flag))=shapes.get(&format!("@allocation_status:{array}")) {*e=flag[0].clone();}
            }
        }
        Expr::Call(n, args) if n == "present" => {
            let [Expr::Ident(param)] = args.as_slice() else {
                bail!("PRESENT requires an optional dummy argument");
            };
            if !shapes.contains_key(&format!("@optional:{param}")) { bail!("PRESENT requires an OPTIONAL dummy argument"); }
            *e = Expr::Logical(!absent.contains(param));
        }
        Expr::Call(n, args) if n == "len" && args.len()==1 => {
            let operand=if let Expr::Call(tag,values)=&args[0] {
                if tag=="@packed_view" {&values[0]} else {&args[0]}
            } else {&args[0]};
            if let Expr::Ident(name)=operand {
                if absent.contains(name) {bail!("reference to absent OPTIONAL dummy `{name}`");}
                if let Some((TypeSpec::Character(length),_))=shapes.get(name) {
                    *e=Expr::IntLit(length.unwrap_or(1).to_string());
                }
            }
        }
        Expr::Call(n, args) if n == "size" => {
            if let Some(Expr::Call(tag,a))=args.first() {if tag=="@packed_view" {
                if args.len()>2 || args.get(1).is_some_and(|d|crate::parameters::integer_constant(d).ok()!=Some(1)) {bail!("SIZE dimension must be 1 for a rank-one array");}
                *e=a[1].clone();return Ok(());
            }}
            let Some(Expr::Ident(array)) = args.first() else {
                let source=args.first().context("SIZE requires ARRAY")?;
                if let Some((_,dims))=crate::vector_subscripts::argument_expression_shape(source,shapes,&HashMap::new())? {
                    if dims.is_empty() {bail!("SIZE argument must be an array");}
                    let value=match args.as_slice() {
                        [_]=>dims.iter().cloned().reduce(|a,b|Expr::Bin(crate::ast::BinOp::Mul,Box::new(a),Box::new(b))).unwrap(),
                        [_,dim]=>{
                            let axis=crate::parameters::integer_constant(dim).context("SIZE dimension must currently be constant")?;
                            if axis<1 || axis as usize>dims.len() {bail!("SIZE dimension must be between 1 and {}",dims.len());}
                            dims[axis as usize-1].clone()
                        },
                        _=>bail!("SIZE expects an array and optional dimension"),
                    };
                    let owner=match source {Expr::Section{name,..}|Expr::Call(name,_)|Expr::Index(name,_)=>Some(name),_=>None};
                    *e=if let Some((owner,flag))=owner.and_then(|n|crate::allocatables::allocated(n,shapes).map(|flag|(n,flag))) {
                        Expr::Call("@allocated_extent".into(),vec![flag,value,Expr::Str(owner.clone())])
                    } else {value};
                    return Ok(());
                }
                bail!("SIZE currently requires an array with a known shape");
            };
            let (_, dims) = shapes
                .get(array)
                .context("SIZE argument must be an array")?;
            if dims.is_empty() {
                bail!("SIZE argument must be an array");
            }
            if let Some(length)=crate::allocatables::length(array,shapes) {
                if args.len()>2 || args.get(1).is_some_and(|d|crate::parameters::integer_constant(d).ok()!=Some(1)) {bail!("SIZE dimension must be 1 for a rank-one array");}
                *e=if let Some(flag)=crate::allocatables::allocated(array,shapes) {Expr::Call("@allocated_extent".into(),vec![flag,length,Expr::Str(array.clone())])} else {length};return Ok(());
            }
            *e = match args.as_slice() {
                [_] => dims
                    .iter()
                    .cloned()
                    .reduce(|a, b| Expr::Bin(crate::ast::BinOp::Mul, Box::new(a), Box::new(b)))
                    .unwrap(),
                [_, dim] => {
                    let mut dim = dim.clone();
                    rewrite(&mut dim, shapes, constants, absent)?;
                    let i = crate::parameters::integer_constant(&dim)?;
                    if i < 1 || i as usize > dims.len() {
                        bail!("SIZE dimension must be between 1 and {}", dims.len());
                    }
                    dims[i as usize - 1].clone()
                }
                _ => bail!("SIZE expects an array and optional dimension"),
            };
        }
        Expr::Call(n, args) if n == "shape" => {
            if let [Expr::Ident(array)] = args.as_slice() {
                if absent.contains(array) { bail!("reference to absent OPTIONAL dummy `{array}`"); }
                if let Some((_, dims)) = shapes.get(array) {
                    if dims.is_empty() { bail!("SHAPE currently requires an array"); }
                    if dims.iter().all(|d| crate::parameters::integer_constant(d).is_ok()) {
                        *e = Expr::Call("@bounds_vector".into(), dims.clone());
                    }
                }
            }
        }
        Expr::Call(n, args) if matches!(n.as_str(), "lbound" | "ubound") => {
            for dim in args.iter_mut().skip(1) { rewrite(dim, shapes, constants, absent)?; }
            if let Some(Expr::Ident(array)) = args.first() {
                if let Some(length)=crate::allocatables::length(array,shapes) {
                    if args.len()>2 || args.get(1).is_some_and(|d|crate::parameters::integer_constant(d).ok()!=Some(1)) {bail!("array bound dimension must be 1 for a rank-one array");}
                    let mut value=if n=="ubound" {length} else {Expr::IntLit("1".into())};
                    if let Some(flag)=crate::allocatables::allocated(array,shapes) {value=Expr::Call("@allocated_extent".into(),vec![flag,value,Expr::Str(array.clone())]);}
                    *e=if args.len()==1 {Expr::Call("@array_constructor".into(),vec![value])} else {value};
                    return Ok(());
                }
                if let Some((_, dims)) = shapes.get(array) {
                    if let Ok(dims) = dims.iter().map(crate::parameters::integer_constant).collect::<Result<Vec<_>>>() {
                        *e = crate::inquiries::bounds(n, &dims, args.get(1))?;
                    }
                }
            }
        }
        Expr::Call(_, args) | Expr::Index(_, args) => {
            for a in args {
                rewrite(a, shapes, constants, absent)?;
            }
        }
        Expr::Bin(_, a, b) => {
            rewrite(a, shapes, constants, absent)?;
            rewrite(b, shapes, constants, absent)?;
        }
        Expr::Un(_, a) => rewrite(a, shapes, constants, absent)?,
        Expr::Section {
            lower,
            upper,
            stride,
            ..
        } => {
            for e in [lower, upper, stride].into_iter().flatten() {
                rewrite(e, shapes, constants, absent)?;
            }
        }

        _ => {}
    }
    if let Ok(n) = crate::parameters::integer_constant(e) {
        *e = Expr::IntLit(n.to_string());
    } else if let Ok(value)=crate::parameters::logical_constant(e,&HashMap::new()) {
        *e=Expr::Logical(value);
    }
    Ok(())
}

// Substitute proven constants only in section bounds; keep ordinary variable
// references so later initialization and unused-variable checks retain them.
fn rewrite_value(
    e: &mut Expr,
    shapes: &Shapes,
    constants: &HashMap<String, Expr>,
    absent: &HashSet<String>,
) -> Result<()> {
    match e {
        Expr::Call(n,_) if matches!(n.as_str(),"size" | "lbound" | "ubound" | "shape" | "present" | "allocated" | "@packed_view") => return rewrite(e,shapes,constants,absent),
        // Literal substring bounds can be evaluated at runtime; retaining the
        // original variables also preserves initialization and usage diagnostics.
        Expr::Call(n, _) if n == "@literal_substring" => return rewrite(e, shapes, &HashMap::new(), absent),
        Expr::Section { .. } => return rewrite(e, shapes, constants, absent),
        Expr::Call(_, args) | Expr::Index(_, args) => {
            for e in args {
                rewrite_value(e, shapes, constants, absent)?;
            }
        }
        Expr::Bin(_, a, b) => {
            rewrite_value(a, shapes, constants, absent)?;
            rewrite_value(b, shapes, constants, absent)?;
        }
        Expr::Un(_, a) => rewrite_value(a, shapes, constants, absent)?,
        _ => {}
    }
    rewrite(e, shapes, &HashMap::new(), absent)
}

// Local arrays that are explicitly deallocated need runtime allocation state.
// Infer bounded backing storage from ALLOCATE shapes known at this call site.
fn prepare_deallocated_locals(
    body: &mut Vec<Stmt>,
    shapes: &mut Shapes,
    constants: &HashMap<String, Expr>,
    absent: &HashSet<String>,
    stable: &HashSet<String>,
) -> Result<()> {
    let candidates: HashSet<_>=body.iter().filter_map(|s|match s {
        Stmt::ArrayDecl {name,dims,..} if dims.len()==1 && matches!(&dims[0],Expr::Ident(n) if n=="@deferred_extent")
            && crate::allocatables::allocated(name,shapes).is_none()
            && body.iter().any(|s|matches!(s,Stmt::DummyIntent {name:n,intent} if n==name && intent=="allocatable"))=>Some(name.clone()),
        _=>None,
    }).collect();
    fn targets(body: &[Stmt], candidates: &HashSet<String>, found: &mut HashSet<String>) {
        for s in body {
            match s {
                Stmt::CallSub { name, args } if name == "@deallocate" => {
                    for e in args {
                        if let Expr::Ident(n) = e {
                            if candidates.contains(n) {
                                found.insert(n.clone());
                            }
                        }
                    }
                }
                Stmt::If {
                    then_body,
                    else_body,
                    ..
                } => {
                    targets(then_body, candidates, found);
                    if let Some(b) = else_body {
                        targets(b, candidates, found);
                    }
                }
                Stmt::Do { body, .. } | Stmt::DoWhile { body, .. } => {
                    targets(body, candidates, found)
                }
                Stmt::Block { body } => {
                    let mut visible = candidates.clone();
                    for s in body {
                        match s {
                            Stmt::ArrayDecl { name, .. } => {
                                visible.remove(name);
                            }
                            Stmt::VarDecl { names, .. } => {
                                for n in names {
                                    visible.remove(n);
                                }
                            }
                            _ => {}
                        }
                    }
                    targets(body, &visible, found);
                }
                Stmt::SelectCase { cases, default, .. } => {
                    for c in cases {
                        targets(&c.body, candidates, found);
                    }
                    if let Some(b) = default {
                        targets(b, candidates, found);
                    }
                }
                _ => {}
            }
        }
    }
    let mut wanted = HashSet::new();
    targets(body, &candidates, &mut wanted);
    if wanted.is_empty() {
        return Ok(());
    }
    let mut local = shapes.clone();
    for s in body.iter() {
        match s {
            Stmt::ArrayDecl { name, kind, dims } => {
                local
                    .entry(name.clone())
                    .or_insert((kind.clone(), dims.clone()));
            }
            Stmt::VarDecl { kind, names } => {
                for n in names {
                    local.entry(n.clone()).or_insert((kind.clone(), vec![]));
                }
            }
            _ => {}
        }
    }
    fn infer(
        body: &[Stmt],
        wanted: &HashSet<String>,
        shapes: &mut Shapes,
        constants: &mut HashMap<String, Expr>,
        absent: &HashSet<String>,
        stable: &HashSet<String>,
        bounds: &mut HashMap<String, i64>,
    ) -> Result<()> {
        for s in body {
            match s {
                Stmt::Assign { name, value } if stable.contains(name) => {
                    let mut value = value.clone();
                    rewrite(&mut value, shapes, constants, absent)?;
                    if crate::parameters::integer_constant(&value).is_ok() {
                        constants.insert(name.clone(), value);
                    }
                }
                Stmt::CallSub { name, args } if name == "@allocate" => {
                    for a in args {
                        if let Expr::Call(n, dims) = a {
                            if wanted.contains(n) {
                                let [dim] = dims.as_slice() else {
                                    bail!("ALLOCATE rank mismatch for `{n}`");
                                };
                                let mut dim = dim.clone();
                                rewrite(&mut dim, shapes, constants, absent)?;
                                let size=crate::parameters::integer_constant(&dim).context("ALLOCATE currently requires a shape known at the call site")?.max(0);
                                bounds
                                    .entry(n.clone())
                                    .and_modify(|v| *v = (*v).max(size))
                                    .or_insert(size);
                                if let Some((_, d)) = shapes.get_mut(n) {
                                    *d = vec![Expr::IntLit(size.to_string())];
                                }
                            }
                        }
                    }
                }
                Stmt::If {
                    then_body,
                    else_body,
                    ..
                } => {
                    infer(
                        then_body,
                        wanted,
                        &mut shapes.clone(),
                        &mut constants.clone(),
                        absent,
                        stable,
                        bounds,
                    )?;
                    if let Some(b) = else_body {
                        infer(
                            b,
                            wanted,
                            &mut shapes.clone(),
                            &mut constants.clone(),
                            absent,
                            stable,
                            bounds,
                        )?;
                    }
                }
                Stmt::Do { body, .. } | Stmt::DoWhile { body, .. } => infer(
                    body,
                    wanted,
                    &mut shapes.clone(),
                    &mut constants.clone(),
                    absent,
                    stable,
                    bounds,
                )?,
                Stmt::Block { body } => {
                    let mut visible = wanted.clone();
                    for s in body {
                        match s {
                            Stmt::ArrayDecl { name, .. } => {
                                visible.remove(name);
                            }
                            Stmt::VarDecl { names, .. } => {
                                for n in names {
                                    visible.remove(n);
                                }
                            }
                            _ => {}
                        }
                    }
                    infer(
                        body,
                        &visible,
                        &mut shapes.clone(),
                        &mut constants.clone(),
                        absent,
                        stable,
                        bounds,
                    )?;
                }
                Stmt::SelectCase { cases, default, .. } => {
                    for c in cases {
                        infer(
                            &c.body,
                            wanted,
                            &mut shapes.clone(),
                            &mut constants.clone(),
                            absent,
                            stable,
                            bounds,
                        )?;
                    }
                    if let Some(b) = default {
                        infer(
                            b,
                            wanted,
                            &mut shapes.clone(),
                            &mut constants.clone(),
                            absent,
                            stable,
                            bounds,
                        )?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    let mut bounds = HashMap::new();
    infer(
        body,
        &wanted,
        &mut local,
        &mut constants.clone(),
        absent,
        stable,
        &mut bounds,
    )?;
    let mut declarations = vec![];
    for s in body.iter_mut() {
        if let Stmt::ArrayDecl { name, dims, kind } = s {
            if wanted.contains(name) {
                *dims = vec![Expr::IntLit(
                    bounds.get(name).copied().unwrap_or(0).to_string(),
                )];
                shapes.insert(name.clone(), (kind.clone(), dims.clone()));
                let mut suffix = 0;
                let (length, flag) = loop {
                    let length = format!("@dealloc_length_{name}_{suffix}");
                    let flag = format!("@dealloc_flag_{name}_{suffix}");
                    if !shapes.contains_key(&length) && !shapes.contains_key(&flag) {
                        break (length, flag);
                    }
                    suffix += 1;
                };
                declarations.extend([
                    Stmt::VarDecl {
                        kind: TypeSpec::Integer(None),
                        names: vec![length.clone()],
                    },
                    Stmt::VarDecl {
                        kind: TypeSpec::Logical,
                        names: vec![flag.clone()],
                    },
                    Stmt::Assign {
                        name: length.clone(),
                        value: Expr::IntLit("0".into()),
                    },
                    Stmt::Assign {
                        name: flag.clone(),
                        value: Expr::Logical(false),
                    },
                    Stmt::DummyIntent {
                        name: name.clone(),
                        intent: format!("@bounded:{length}:{flag}"),
                    },
                ]);
            }
        }
    }
    body.retain(|s|!matches!(s,Stmt::DummyIntent {name,intent} if wanted.contains(name) && intent=="allocatable"));
    declarations.append(body);
    *body = declarations;
    crate::allocatables::metadata(body, shapes);
    Ok(())
}
fn specialize_character_kind(kind:&mut TypeSpec,shapes:&Shapes,constants:&HashMap<String,Expr>,absent:&HashSet<String>)->Result<()> {
    if let TypeSpec::CharacterLength(length)=kind {
        rewrite(length,shapes,constants,absent)?;
        *kind=crate::parameters::concrete_kind(kind.clone())?;
    }
    Ok(())
}
fn specialize(
    body: &mut Vec<Stmt>,
    shapes: &mut Shapes,
    absent: &HashSet<String>,
    constants: &mut HashMap<String, Expr>,
    stable: &HashSet<String>,
) -> Result<()> {
    let _work=crate::compile_profile::Work::new("array_calls.specialize");
    let statement_location = std::cell::Cell::new(None);
    let result = (|| -> Result<()> {
    crate::allocatables::prepare_matrices(body, shapes, constants)?;
    crate::modules::bind_scope(body)?;
    prepare_deallocated_locals(body, shapes, constants, absent, stable)?;
    if let Some(Stmt::CallSub { name, args }) = body.first() {
        if name == "@forall" || name == "@do_step" {
            for control in args.chunks_exact(4) {
                if let Expr::Ident(index) = &control[0] { constants.remove(index); }
            }
        }
    }
    let allocatable: HashSet<_> = body
        .iter()
        .filter_map(|s| match s {
            Stmt::DummyIntent { name, intent } if intent == "allocatable" => Some(name.clone()),
            _ => None,
        })
        .collect();
    let mut allocated = HashSet::new();
    let deferred: HashMap<_, _> = body
        .iter()
        .filter_map(|s| match s {
            Stmt::ArrayDecl { name, kind, dims }
                if dims
                    .iter()
                    .any(|d| matches!(d, Expr::Ident(n) if n == "@deferred_extent")) && !shapes.contains_key(&format!("@pointer:{name}")) =>
            {
                Some((name.clone(), (kind.clone(), dims.clone())))
            }
            _ => None,
        })
        .collect();
    body.retain(|s| !matches!(s, Stmt::ArrayDecl { name, .. } if deferred.contains_key(name)));
    let mut output = Vec::new();
    // A deferred array that ALLOCATE gives a fixed shape keeps its
    // allocation status in a variable, for ALLOCATED.
    let mut names: Vec<&String> = deferred.keys().collect();
    names.sort();
    for n in names {
        let flag = format!("@allocation_status${n}");
        output.push(Stmt::VarDecl { kind: TypeSpec::Logical, names: vec![flag.clone()] });
        output.push(Stmt::Assign { name: flag.clone(), value: Expr::Logical(false) });
        shapes.insert(format!("@allocation_status:{n}"), (TypeSpec::Logical, vec![Expr::Ident(flag)]));
    }
    for mut s in std::mem::take(body) {
        if let Some(p) = crate::source_diagnostics::statement_offset(&s) { statement_location.set(Some(p)); }
        let pending: HashSet<_> = deferred
            .keys()
            .filter(|n| !allocated.contains(*n))
            .cloned()
            .collect();
        check_allocated(&s, &pending)?;
        match &mut s {
            Stmt::ArrayDecl { name, kind, dims } => {
                specialize_character_kind(kind,shapes,constants,absent)?;
                for d in dims.iter_mut() {
                    rewrite(d, shapes, constants, absent)?;
                }
                shapes.insert(name.clone(), (kind.clone(), dims.clone()));
            }
            Stmt::VarDecl { names, kind } => {
                if let TypeSpec::CharacterLength(length) = kind {
                    if !crate::substrings::deferred(&TypeSpec::CharacterLength(length.clone())) {
                        rewrite(length, shapes, constants, absent)?;
                        if let Err(error) = crate::parameters::concrete_kind(TypeSpec::CharacterLength(length.clone())) {
                            if crate::parameters::integer_constant(length).is_ok() {return Err(error);}
                            let ty = crate::inquiries::model_type(length, &|n|shapes.get(n).map(|(k,d)|(k.clone(),d.len())))?
                                .or_else(|| scalar_actual_kind(length, shapes).ok());
                            if !matches!(ty, Some(TypeSpec::Integer(_))) || array_actual(length, shapes) {
                                bail!("automatic CHARACTER length must be a scalar INTEGER expression");
                            }
                            let saved = format!("@automatic_character_length${}", names[0]);
                            let capacity = crate::substrings::MAX_EXPRESSION_LENGTH;
                            output.push(Stmt::VarDecl {kind:TypeSpec::Integer(Some(8)),names:vec![saved.clone()]});
                            output.push(Stmt::Assign {name:saved.clone(),value:Expr::Call("max".into(),vec![Expr::IntLit("0".into()),length.as_ref().clone()])});
                            output.push(Stmt::If {cond:Expr::Bin(BinOp::Gt,Box::new(Expr::Ident(saved.clone())),Box::new(Expr::IntLit(capacity.to_string()))),then_body:vec![Stmt::CallSub{name:"@error_stop".into(),args:vec![Expr::Str("automatic CHARACTER length is too large".into())]}],else_body:None});
                            shapes.insert(saved.clone(),(TypeSpec::Integer(Some(8)),vec![]));
                            for name in names.iter() {
                                output.push(Stmt::DummyIntent{name:name.clone(),intent:format!("@character_spec_length:{saved}")});
                                output.push(Stmt::CallSub{name:"@automatic_character".into(),args:vec![Expr::Ident(name.clone())]});
                                shapes.insert(format!("@character_spec_length:{name}"),(TypeSpec::Integer(Some(8)),vec![Expr::Ident(saved.clone())]));
                            }
                            *kind = TypeSpec::Character(Some(capacity));
                        }
                    }
                }
                specialize_character_kind(kind,shapes,constants,absent)?;
                for n in names {
                    shapes.insert(n.clone(), (kind.clone(), vec![]));
                }
            }
            Stmt::CallSub { name, args } if name == "@allocate" => {
                for a in args {
                    // POINTER allocation is lowered with the pointer descriptors.
                    if let Expr::Ident(n) | Expr::Call(n, _) = a {
                        if shapes.contains_key(&format!("@pointer:{n}")) {
                            if let Expr::Call(_, dims) = a {
                                for d in dims {rewrite_value(d,shapes,constants,absent)?;}
                            }
                            output.push(Stmt::CallSub {name:"@allocate".into(),args:vec![a.clone()]});
                            continue;
                        }
                    }
                    let Expr::Call(n, dims) = a else {
                        bail!("ALLOCATE expects array bounds");
                    };
                    if crate::allocatables::allocated(n,shapes).is_some() {
                        for d in dims {rewrite_value(d,shapes,constants,absent)?;}
                        output.push(Stmt::CallSub {name:"@allocate".into(),args:vec![a.clone()]});
                        continue;
                    }
                    if !allocatable.contains(n) {
                        bail!("ALLOCATE requires ALLOCATABLE array `{n}`");
                    }
                    if !allocated.insert(n.clone()) {
                        bail!("repeated ALLOCATE of `{n}` without DEALLOCATE is not supported");
                    }
                    let (kind, declared_dims) = deferred
                        .get(n)
                        .context(
                            "ALLOCATE requires a local deferred-shape array declared in this scope",
                        )?
                        .clone();
                    for d in dims.iter_mut() {
                        rewrite(d, shapes, constants, absent)?;
                    }
                    if dims.len() != declared_dims.len() {
                        bail!("ALLOCATE rank mismatch for `{n}`");
                    }
                    if !declared_dims
                        .iter()
                        .all(|d| matches!(d, Expr::Ident(n) if n == "@deferred_extent"))
                    {
                        bail!("ALLOCATABLE array `{n}` requires all dimensions to be deferred");
                    }
                    if dims
                        .iter()
                        .any(|d| crate::parameters::integer_constant(d).is_err())
                    {
                        bail!("ALLOCATE currently requires a shape known at the call site");
                    }
                    // Nonpositive extents describe an empty allocated array.
                    for d in dims.iter_mut() {
                        *d=Expr::IntLit(crate::parameters::integer_constant(d)?.max(0).to_string());
                    }
                    shapes.insert(n.clone(), (kind.clone(), dims.clone()));
                    output.push(Stmt::Assign { name: format!("@allocation_status${n}"), value: Expr::Logical(true) });
                    output.push(Stmt::ArrayDecl {
                        name: n.clone(),
                        kind,
                        dims: dims.clone(),
                    });
                }
                continue;
            }
            Stmt::CallSub {name,args} if name=="@deallocate"=>{
                crate::allocatables::deallocation_targets(args)?;
                let cleared: Vec<Stmt> = args.iter().filter_map(|a| match a {
                    Expr::Ident(n) if shapes.contains_key(&format!("@allocation_status:{n}")) =>
                        Some(Stmt::Assign { name: format!("@allocation_status${n}"), value: Expr::Logical(false) }),
                    _ => None,
                }).collect();
                output.push(s);output.extend(cleared);continue;
            }
            Stmt::Assign { name, value } => {
                if absent.contains(name) { bail!("assignment to absent OPTIONAL dummy `{name}`"); }
                let mut folded = value.clone();
                rewrite(&mut folded, shapes, constants, absent)?;
                if stable.contains(name)
                    && shapes.get(name).is_some_and(|(_, dims)| dims.is_empty())
                    && crate::parameters::integer_constant(&folded).is_ok()
                {
                    constants.insert(name.clone(), folded);
                }
                rewrite_value(value, shapes, constants, absent)?;
            }
            Stmt::AssignIndex { value, indices, .. } => {
                rewrite_value(value, shapes, constants, absent)?;
                for e in indices {
                    rewrite_value(e, shapes, constants, absent)?;
                }
            }
            Stmt::CallSub { name, args } if name == "@forall" || name == "@do_step" => {
                for control in args.chunks_exact_mut(4) {
                    for arg in &mut control[1..] { rewrite(arg, shapes, constants, absent)?; }
                }
            }
            Stmt::CallSub { args, .. } => {
                for e in args {
                    // Association needs the storage identity, not a value view.
                    if matches!(e,Expr::Ident(n) if shapes.get(n).is_some_and(|(_,d)|!d.is_empty())) {continue;}
                    rewrite_value(e, shapes, constants, absent)?;
                }
            }
            Stmt::Print { items: args } => {
                for e in args {
                    rewrite_value(e, shapes, constants, absent)?;
                }
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                rewrite(cond, shapes, constants, absent)?;
                fold_logical(cond);
                if let Expr::Logical(value) = cond {
                    let mut chosen = if *value {
                        std::mem::take(then_body)
                    } else {
                        else_body.take().unwrap_or_default()
                    };
                    specialize(&mut chosen, shapes, absent, constants, stable)?;
                    let returned=matches!(chosen.iter().rev().find(|s|!matches!(s,Stmt::SourceLocation(_))),Some(Stmt::Return(_)));
                    output.extend(chosen);
                    if returned {break;}
                    continue;
                }
                specialize(
                    then_body,
                    &mut shapes.clone(),
                    absent,
                    &mut constants.clone(),
                    stable,
                )?;
                if let Some(b) = else_body {
                    specialize(
                        b,
                        &mut shapes.clone(),
                        absent,
                        &mut constants.clone(),
                        stable,
                    )?;
                }
            }
            Stmt::Do {
                start, end, body, ..
            } => {
                rewrite(start, shapes, constants, absent)?;
                rewrite(end, shapes, constants, absent)?;
                specialize(
                    body,
                    &mut shapes.clone(),
                    absent,
                    &mut constants.clone(),
                    stable,
                )?;
            }
            Stmt::Block { body } => {
                let mut local = shapes.clone();
                let mut values = constants.clone();
                // A BLOCK declaration shadows both the outer storage and its
                // allocation metadata, even when the source name is identical.
                for declaration in body.iter() {
                    let names = match declaration {
                        Stmt::ArrayDecl { name, .. } => vec![name.clone()],
                        Stmt::VarDecl { names, .. } => names.clone(),
                        _ => vec![],
                    };
                    for name in names {
                        local.remove(&name);
                        local.remove(&format!("@allocated:{name}"));
                        local.remove(&format!("@extent:{name}"));
                        local.remove(&format!("@axes:{name}"));
                        local.remove(&format!("@axis_limits:{name}"));
                        local.remove(&format!("@optional:{name}"));
                        values.remove(&name);
                    }
                }
                let forall=matches!(body.first(),Some(Stmt::CallSub{name,..}) if name=="@forall");
                specialize(body, &mut local, absent, &mut values, stable)?;
                if forall {
                    for statement in body {
                        if let Stmt::AssignIndex {indices,..}=statement {
                            for e in indices {rewrite(e,&local,&values,absent)?;}
                        }
                    }
                }
            }
            _ => {}
        }
        output.push(s);
        if matches!(output.last(),Some(Stmt::Return(_))) {break;}
    }
    *body = output;
    crate::heap::automatic(body,shapes)?;
    Ok(())
    })();
    result.map_err(|e| crate::source_diagnostics::at(e, statement_location.get()))
}
// Resolve a CHARACTER function's fixed declarations and stable local constants
// while its original dummy names still identify the associated array shapes.
pub(crate) fn specialize_character_function(body:&mut Vec<Stmt>,shapes:&mut Shapes,constants:&HashMap<String,Expr>)->Result<()> {
    let stable=stable(body);
    specialize(body,shapes,&HashSet::new(),&mut constants.clone(),&stable)
}
pub(crate) fn check_allocated(s: &Stmt, pending: &HashSet<String>) -> Result<()> {
    check_allocated_with_interfaces(s,pending,&HashMap::new())
}
/// ALLOCATABLE dummy arguments receive descriptors, not reads of array data.
pub(crate) fn check_allocated_with_interfaces(s:&Stmt,pending:&HashSet<String>,
    interfaces:&HashMap<String,Vec<usize>>)->Result<()> {
    fn sequence(body:&[Stmt],pending:&HashSet<String>,interfaces:&HashMap<String,Vec<usize>>)->Result<()> {
        let mut live=pending.clone();
        for s in body {
            check_allocated_with_interfaces(s,&live,interfaces)?;
            if let Stmt::CallSub{name,args}=s {
                if name=="@allocate" || name=="@deallocate" {
                    for arg in args {
                        let n=match arg {Expr::Ident(n)|Expr::Call(n,_)|Expr::Section{name:n,..}=>n,_=>continue};
                        if name=="@allocate" {live.remove(n);}
                        else if pending.contains(n) {live.insert(n.clone());}
                    }
                }
            }
        }
        Ok(())
    }
    fn name(n: &str, pending: &HashSet<String>) -> Result<()> {
        if pending.contains(n) {
            bail!("array `{n}` is used before ALLOCATE");
        }
        Ok(())
    }
    fn expr(e: &Expr, pending: &HashSet<String>, interfaces:&HashMap<String,Vec<usize>>) -> Result<()> {
        match e {
            Expr::Call(n,_) if matches!(n.as_str(),"allocated"|"len"|"kind"|"present")=>{},
            Expr::Ident(n) => name(n, pending)?,
            Expr::Call(n, args) | Expr::Index(n, args) => {
                name(n, pending)?;
                for (i,a) in args.iter().enumerate() {
                    if matches!(e,Expr::Call(..)) && matches!(a,Expr::Ident(_))
                        && interfaces.get(n).is_some_and(|positions|positions.contains(&i)) {continue;}
                    expr(a, pending, interfaces)?;
                }
            }
            Expr::Bin(_, a, b) => {
                expr(a, pending, interfaces)?;
                expr(b, pending, interfaces)?;
            }
            Expr::Un(_, a) => expr(a, pending, interfaces)?,
            Expr::Section {
                name: n,
                lower,
                upper,
                stride,
            } => {
                name(n, pending)?;
                for a in [lower, upper, stride].into_iter().flatten() {
                    expr(a, pending, interfaces)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    match s {
        Stmt::Assign { name: n, value } => {
            name(n, pending)?;
            expr(value, pending, interfaces)?;
        }
        Stmt::AssignIndex {
            name: n,
            indices,
            value,
        } => {
            name(n, pending)?;
            for e in indices {
                expr(e, pending, interfaces)?;
            }
            expr(value, pending, interfaces)?;
        }
        Stmt::CallSub { name: n, .. } if n == "@allocate" || n=="@deallocate" => {}
        Stmt::CallSub { args, .. } | Stmt::Read { args } | Stmt::Print { items: args } => {
            for e in args {
                expr(e, pending, interfaces)?;
            }
        }
        Stmt::Return(Some(e)) => expr(e, pending, interfaces)?,
        Stmt::ArrayDecl { dims, .. } => {
            for e in dims {
                expr(e, pending, interfaces)?;
            }
        }
        Stmt::SelectCase {
            expr: e,
            cases,
            default,
        } => {
            expr(e, pending, interfaces)?;
            for c in cases {
                sequence(&c.body,pending,interfaces)?;
            }
            if let Some(b) = default {
                sequence(b,pending,interfaces)?;
            }
        }
        Stmt::If {
            cond,
            then_body,
            else_body,
        } => {
            expr(cond, pending, interfaces)?;
            // Deep record copies read an allocatable component only on the
            // branch where ALLOCATED proves its descriptor is live.
            let (test, positive) = match cond {
                Expr::Un(crate::ast::UnOp::Not, test) => (test.as_ref(), false),
                test => (test, true),
            };
            let mut live = pending.clone();
            if let Expr::Call(n, args) = test {
                if n == "allocated" {
                    if let [Expr::Ident(n)] = args.as_slice() { live.remove(n); }
                }
            }
            sequence(then_body,if positive { &live } else { pending },interfaces)?;
            if let Some(b) = else_body {
                sequence(b,if positive { pending } else { &live },interfaces)?;
            }
        }
        Stmt::Do {
            start, end, body, ..
        } => {
            expr(start, pending, interfaces)?;
            expr(end, pending, interfaces)?;
            sequence(body,pending,interfaces)?;
        }
        Stmt::DoWhile { cond, body } => {
            expr(cond, pending, interfaces)?;
            sequence(body,pending,interfaces)?;
        }
        Stmt::Block { body } => {
            sequence(body,pending,interfaces)?;
        }
        _ => {}
    }
    Ok(())
}
fn stable(body: &[Stmt]) -> HashSet<String> {
    fn scan(body: &[Stmt], counts: &mut HashMap<String, usize>, nested: bool) {
        for s in body {
            match s {
                Stmt::Assign { name, .. } => {
                    *counts.entry(name.clone()).or_default() += if nested { 2 } else { 1 }
                }
                Stmt::Do { var, body, .. } => {
                    counts.insert(var.clone(), 2);
                    scan(body, counts, true);
                }
                Stmt::If {
                    then_body,
                    else_body,
                    ..
                } => {
                    scan(then_body, counts, true);
                    if let Some(b) = else_body {
                        scan(b, counts, true);
                    }
                }
                Stmt::DoWhile { body, .. } | Stmt::Block { body } => scan(body, counts, true),
                Stmt::CallSub { name, .. } if name == "@forall" => {}
                Stmt::CallSub { args, .. } | Stmt::Read { args } => {
                    for a in args {
                        if let Expr::Ident(n) = a {
                            counts.insert(n.clone(), 2);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut counts = HashMap::new();
    scan(body, &mut counts, false);
    // ALLOCATE/DEALLOCATE update these values in a later lowering pass.
    // Their declaration-time initializers do not make them constants.
    for statement in body {
        if let Stmt::DummyIntent {intent,..}=statement {
            if let Some(rest)=intent.strip_prefix("@bounded_shape:").or_else(||intent.strip_prefix("@bounded_lower:")) {for axis in rest.split(':') {counts.remove(axis);}}
            if let Some(rest)=intent.strip_prefix("@bounded:") {
                if let Some((length,flag))=rest.split_once(':') {
                    counts.remove(length);
                    counts.remove(flag);
                }
            }
        }
    }
    counts
        .into_iter()
        .filter_map(|(n, c)| (c == 1).then_some(n))
        .collect()
}
fn validate_input_writes(body: &[Stmt], inputs: &HashSet<String>) -> Result<()> {
    for s in body {
        match s {
            Stmt::Assign { name, .. }
            | Stmt::AssignIndex { name, .. }
            | Stmt::Do { var: name, .. }
                if inputs.contains(name) =>
            {
                bail!("cannot modify INTENT(IN) dummy `{name}`")
            }
            Stmt::CallSub {name,args} if name=="@allocate" && args.iter().any(|e|matches!(e,Expr::Call(n,_) if inputs.contains(n))) => bail!("cannot allocate an INTENT(IN) dummy"),
            Stmt::CallSub {name,args} if name=="@deallocate" && args.iter().any(|e|matches!(e,Expr::Ident(n) if inputs.contains(n))) => bail!("cannot deallocate an INTENT(IN) dummy"),
            Stmt::If {
                then_body,
                else_body,
                ..
            } => {
                validate_input_writes(then_body, inputs)?;
                if let Some(b) = else_body {
                    validate_input_writes(b, inputs)?;
                }
            }
            Stmt::Block {body}=>{
                let mut local=inputs.clone();
                for declaration in body {match declaration {
                    Stmt::VarDecl {names,..}=>for name in names {local.remove(name);},
                    Stmt::ArrayDecl {name,..}=>{local.remove(name);},_=>{},
                }}
                validate_input_writes(body,&local)?;
            }
            Stmt::Do { body, .. } | Stmt::DoWhile { body, .. } => {
                validate_input_writes(body, inputs)?
            }
            _ => {}
        }
    }
    Ok(())
}
// CHARACTER constructors need CHARACTER storage before array-dummy specialization;
// the numeric reduction materializer cannot provide that storage.
pub(crate) fn character_constructor(actual:&mut Expr, shapes:&Shapes, prefix:&mut Vec<Stmt>, serial:&mut usize)->Result<Option<(TypeSpec,i64,Expr)>> {
    if matches!(actual,Expr::Call(n,_) if matches!(n.as_str(),"reshape"|"transpose")) {
        let (kind,items)=crate::character_elementals::Lower::fixed_items(actual,shapes)?;
        *actual=if items.is_empty() {crate::empty_constructors::parsed(kind,items)} else {Expr::Call("@array_constructor".into(),items)};
    }
    if let Expr::Call(tag,args)=actual {
        if tag=="@packed_view" && args.len()==2 {
            if let Expr::Ident(n)=&args[0] {
                if let Some((kind,dims))=shapes.get(n) {
                    if matches!(kind,TypeSpec::Character(_)) && dims.len()==1 {
                        return Ok(Some((kind.clone(),crate::parameters::integer_constant(&dims[0])?,args[1].clone())));
                    }
                }
            }
        }
        if tag=="pack" && args.len()==3 {
            let mut local=shapes.clone();
            let mut source=args[0].clone();
            let (kind,capacity,extent)=if let Expr::Ident(n)=&source {
                let (kind,dims)=local.get(n).context("undeclared PACK ARRAY")?;
                if dims.len()!=1 || !matches!(kind,TypeSpec::Character(_)) {return Ok(None);}
                (kind.clone(),crate::parameters::integer_constant(&dims[0])?,crate::allocatables::length(n,&local).unwrap_or(dims[0].clone()))
            } else {character_constructor(&mut source,&local,prefix,serial)?.context("CHARACTER PACK ARRAY requires bounded rank-one storage")?};
            for s in prefix.iter() {if let Stmt::ArrayDecl{kind,name,dims}=s {local.insert(name.clone(),(kind.clone(),dims.clone()));}}
            let mut mask=args[1].clone();
            let (mask_value,mask_count,mask_kind)=crate::reductions::elemental_element(&mask,&Expr::IntLit("1".into()),&local)?;
            if mask_kind!=TypeSpec::Logical {bail!("PACK MASK must be LOGICAL");}
            let mask_extent=if mask_count.is_some() {
                let (_,_,length)=crate::reductions::argument(&mut mask,&local,prefix,serial)?;
                Some(length)
            } else {mask=mask_value;None};
            for s in prefix.iter() {match s {
                Stmt::ArrayDecl{kind,name,dims}=>{local.insert(name.clone(),(kind.clone(),dims.clone()));},
                Stmt::VarDecl{kind,names}=>for n in names {local.insert(n.clone(),(kind.clone(),vec![]));},_=>{}
            }}
            let mut vector=args[2].clone();
            let has_vector=!matches!(&vector,Expr::Call(n,_) if n=="@no_vector");
            let vector_info=if has_vector {
                let info=if let Expr::Ident(n)=&vector {
                    let (k,d)=local.get(n).context("undeclared PACK VECTOR")?;
                    if d.len()!=1 {bail!("PACK VECTOR must be rank one");}
                    (k.clone(),crate::parameters::integer_constant(&d[0])?,crate::allocatables::length(n,&local).unwrap_or(d[0].clone()))
                } else {character_constructor(&mut vector,&local,prefix,serial)?.context("CHARACTER PACK VECTOR requires bounded storage")?};
                if info.0!=kind {bail!("PACK VECTOR type and CHARACTER length must match ARRAY");}
                Some(info)
            } else {None};
            *serial+=1;
            let temp=format!("@call_character_pack_{serial}");
            let index=format!("@call_character_pack_index_{serial}");
            let cursor=format!("@call_character_pack_length_{serial}");
            let id=|n:&str|Expr::Ident(n.into());
            let int=|n:i64|Expr::IntLit(n.to_string());
            let bin=|op,a,b|Expr::Bin(op,Box::new(a),Box::new(b));
            let capacity=vector_info.as_ref().map_or(capacity,|v|v.1);
            prefix.push(Stmt::ArrayDecl{kind:kind.clone(),name:temp.clone(),dims:vec![int(capacity)]});
            prefix.push(Stmt::VarDecl{kind:TypeSpec::Integer(Some(8)),names:vec![index.clone(),cursor.clone()]});
            prefix.push(Stmt::Assign{name:cursor.clone(),value:int(0)});
            if mask_count.is_none() {
                let scalar=format!("@call_character_pack_mask_{serial}");
                prefix.push(Stmt::VarDecl{kind:TypeSpec::Logical,names:vec![scalar.clone()]});
                prefix.push(Stmt::Assign{name:scalar.clone(),value:mask});
                mask=id(&scalar);
            }
            if let Some(length)=mask_extent {prefix.push(Stmt::If{cond:bin(crate::ast::BinOp::Ne,extent.clone(),length),then_body:vec![Stmt::CallSub{name:"@error_stop".into(),args:vec![Expr::Str("PACK MASK shape must conform to ARRAY".into())]}],else_body:None});}
            let condition=if mask_count.is_some() {crate::reductions::argument_element(&mask,&id(&index),&local)?} else {mask};
            let Expr::Ident(source)=source else {bail!("CHARACTER PACK ARRAY must resolve to array storage");};
            let mut selected=vec![Stmt::Assign{name:cursor.clone(),value:bin(crate::ast::BinOp::Add,id(&cursor),int(1))}];
            if let Some((_,_,length))=&vector_info {selected.push(Stmt::If{cond:bin(crate::ast::BinOp::Gt,id(&cursor),length.clone()),then_body:vec![Stmt::CallSub{name:"@error_stop".into(),args:vec![Expr::Str("PACK VECTOR has too few elements for MASK".into())]}],else_body:None});}
            selected.push(Stmt::AssignIndex{name:temp.clone(),indices:vec![id(&cursor)],value:Expr::Index(source,vec![id(&index)])});
            prefix.push(Stmt::Do{var:index.clone(),start:int(1),end:extent,body:vec![Stmt::If{cond:condition,then_body:selected,else_body:None}]});
            let length=if let Some((_,_,length))=vector_info {
                let Expr::Ident(vector)=vector else {bail!("CHARACTER PACK VECTOR must resolve to array storage");};
                prefix.push(Stmt::Do{var:index.clone(),start:bin(crate::ast::BinOp::Add,id(&cursor),int(1)),end:length.clone(),body:vec![Stmt::AssignIndex{name:temp.clone(),indices:vec![id(&index)],value:Expr::Index(vector,vec![id(&index)])}]});
                length
            } else {id(&cursor)};
            *actual=Expr::Call("@packed_view".into(),vec![id(&temp),length.clone()]);
            return Ok(Some((kind,capacity,length)));
        }
    }
    let empty=crate::empty_constructors::kind(actual)?;
    let mut section_kind=None;
    // The elements of a rank-one CHARACTER section of constant bounds, or
    // None for another section.
    fn section_elements(e:&Expr,shapes:&Shapes)->Result<Option<(TypeSpec,Vec<Expr>)>> {
        let Expr::Section{name,lower,upper,stride}=e else {return Ok(None)};
        let (kind,dims)=shapes.get(name).context("undeclared CHARACTER section actual")?;
        if !matches!(kind,TypeSpec::Character(_)) || dims.len()!=1 {return Ok(None);}
        let extent=crate::parameters::integer_constant(&dims[0])?;
        let step=stride.as_deref().map(crate::parameters::integer_constant).transpose()?.unwrap_or(1);
        if step==0 {bail!("CHARACTER section stride must not be zero");}
        let first=lower.as_deref().map(crate::parameters::integer_constant).transpose()?.unwrap_or(1);
        let last=upper.as_deref().map(crate::parameters::integer_constant).transpose()?.unwrap_or(extent);
        let distance=(i128::from(last)-i128::from(first))*i128::from(step.signum());
        let count=if distance<0 {0} else {distance/i128::from(step).abs()+1};
        if count>1024 {bail!("CHARACTER section actuals support at most 1024 elements");}
        if count>0 && (first<1 || first>extent || last<1 || last>extent) {bail!("CHARACTER section actual is outside the array bounds");}
        Ok(Some((kind.clone(),(0..count).map(|i|Expr::Index(name.clone(),vec![Expr::IntLit((i128::from(first)+i*i128::from(step)).to_string())])).collect())))
    }
    let values=match actual {
        Expr::Section{..}=>{
            let Some((kind,values))=section_elements(actual,shapes)? else {return Ok(None)};
            section_kind=Some(kind);
            values
        },
        // Sections and whole arrays of constant extent among the items
        // contribute their elements in order.
        Expr::Call(tag,items) if tag=="@array_constructor"=>{
            let mut values=vec![];
            for item in items.iter() {
                let whole=match item {
                    Expr::Ident(n)=>match shapes.get(n) {
                        Some((TypeSpec::Character(_),dims)) if dims.len()==1 && crate::parameters::integer_constant(&dims[0]).is_ok()=>
                            Some(Expr::Section{name:n.clone(),lower:None,upper:None,stride:None}),
                        _=>None,
                    },
                    _=>None,
                };
                match section_elements(whole.as_ref().unwrap_or(item),shapes)? {
                    Some((_,elements))=>values.extend(elements),
                    None=>values.push(item.clone()),
                }
            }
            values
        },
        _ if empty.as_ref().is_some_and(|k|matches!(k,TypeSpec::Character(_)))=>vec![],
        _=>return Ok(None),
    };
    // An item whose length is known only at run time, as `s(1:k)` or
    // `trim(s)`, must have the length of the others; the constructor takes
    // the length of an item known when compiling.
    fn runtime_length(e:&Expr,shapes:&Shapes)->bool {
        let constant=|b:&Option<Box<Expr>>|b.as_deref().is_none_or(|e|crate::parameters::integer_constant(e).is_ok());
        match e {
            Expr::Section{name,lower,upper,stride:None} if matches!(shapes.get(name),Some((TypeSpec::Character(_),d)) if d.is_empty()) => !constant(lower)||!constant(upper),
            Expr::Bin(BinOp::Concat,a,b)=>runtime_length(a,shapes)||runtime_length(b,shapes),
            Expr::Call(n,a) if n=="trim" && a.len()==1 => !matches!(a[0],Expr::Str(_)),
            Expr::Call(n,a) if matches!(n.as_str(),"adjustl"|"adjustr") && a.len()==1 => runtime_length(&a[0],shapes),
            _=>false,
        }
    }
    let first=values.iter().find(|v|!runtime_length(v,shapes)).or(values.first());
    let kind=if let Some(value)=first {scalar_actual_kind(value,shapes)?} else {empty.or(section_kind).context("empty CHARACTER constructor requires an explicit type")?};
    if !matches!(kind,TypeSpec::Character(_)) {bail!("CHARACTER array actual requires CHARACTER constructor elements");}
    for value in &values {
        if matches!(value,Expr::Ident(n) if shapes.get(n).is_some_and(|(_,dims)|!dims.is_empty())) {bail!("CHARACTER array actual constructor elements must currently be scalar");}
        if !runtime_length(value,shapes) && scalar_actual_kind(value,shapes)?!=kind {bail!("CHARACTER constructor elements must have equal lengths");}
    }
    if values.len()>1024 {bail!("CHARACTER array actual constructors support at most 1024 elements");}
    *serial+=1;let temp=format!("@call_character_array_{serial}");let count=values.len() as i64;
    prefix.push(Stmt::ArrayDecl {kind:kind.clone(),name:temp.clone(),dims:vec![Expr::IntLit(count.to_string())]});
    for (i,value) in values.into_iter().enumerate() {prefix.push(Stmt::AssignIndex {name:temp.clone(),indices:vec![Expr::IntLit((i+1).to_string())],value});}
    *actual=Expr::Ident(temp);
    Ok(Some((kind,count,Expr::IntLit(count.to_string()))))
}

// A declaration shadows the whole inherited binding, not just its type.
// Keep host metadata only for names actually inherited by the callee.
fn shadow_declarations(body:&[Stmt],shapes:&mut Shapes) {
    let declared:HashSet<_>=body.iter().flat_map(|s|match s {
        Stmt::VarDecl{names,..}=>names.clone(),
        Stmt::ArrayDecl{name,..}=>vec![name.clone()],
        _=>vec![],
    }).collect();
    shapes.retain(|key,_| {
        let owner=key.strip_prefix('@').and_then(|key|key.split_once(':')).map(|(_,owner)|owner);
        !declared.contains(key) && !owner.is_some_and(|name|declared.contains(name))
    });
    crate::allocatables::metadata(body,shapes);
}

thread_local! {
    /// Fingerprints of the bodies left by the previous expansion round.
    static EXPANDED: std::cell::RefCell<HashSet<u64>> = Default::default();
}
/// A hash of a body's statements, nested bodies included. With `record`,
/// the fingerprint of every nested body is collected too.
pub(crate) fn fingerprint(body: &mut [Stmt], mut record: Option<&mut HashSet<u64>>) -> u64 {
    use std::hash::Hasher;
    struct Sink(std::collections::hash_map::DefaultHasher);
    impl std::fmt::Write for Sink {
        fn write_str(&mut self, s: &str) -> std::fmt::Result { self.0.write(s.as_bytes()); Ok(()) }
    }
    let mut sink = Sink(Default::default());
    for s in body.iter_mut() {
        // Hash nested bodies separately, so each is formatted once.
        let mut nested: Vec<Vec<Stmt>> = crate::procedure_arguments::children(s).into_iter().map(std::mem::take).collect();
        let _ = std::fmt::Write::write_fmt(&mut sink, format_args!("{s:?}"));
        for b in &mut nested { sink.0.write_u64(fingerprint(b, record.as_deref_mut())); }
        for (slot, b) in crate::procedure_arguments::children(s).into_iter().zip(nested) { *slot = b; }
    }
    let f = sink.0.finish();
    if let Some(r) = record { r.insert(f); }
    f
}
/// Remember the bodies of `p` as expanded, for the next round to skip.
fn record_expanded(body: &mut [Stmt]) {
    let mut set = HashSet::new();
    fingerprint(body, Some(&mut set));
    EXPANDED.with(|e| *e.borrow_mut() = set);
}
/// A nested body unchanged since the previous round has nothing new to
/// expand: rebuilding its scope and revisiting it would only repeat work.
fn already_expanded(body: &mut [Stmt], active: &[String]) -> bool {
    active.is_empty() && EXPANDED.with(|e| { let e = e.borrow(); !e.is_empty() && e.contains(&fingerprint(body, None)) })
}
fn expand(
    body: &mut Vec<Stmt>,
    inherited: &Shapes,
    routines: &HashMap<String, Routine>,
    procedures: &std::sync::Arc<HashMap<String,Vec<String>>>,
    functions: &HashMap<String,TypeSpec>,
    function_lower: &crate::character_elementals::Lower,
    active: &mut Vec<String>,
    serial: &mut usize,
) -> Result<()> {
    let statement_location = std::cell::Cell::new(None);
    let result = (|| -> Result<()> {
    let environment_work=crate::compile_profile::Work::new("array_calls.environment");
    let mut inherited=if body.iter().any(|s|matches!(s,Stmt::DummyIntent{intent,..} if intent=="@native_recursive")) {Shapes::new()} else {inherited.clone()};
    // Scalar actual checking needs the same known ELEMENTAL result types as
    // array expression lowering, including within native recursive scopes.
    inherited.extend(functions.iter().map(|(name, kind)|
        (format!("@elemental:{name}"), (kind.clone(), vec![]))));
    shadow_declarations(body,&mut inherited);
    for s in body.iter() {
        if let Stmt::DummyIntent{name,intent}=s {
            if matches!(intent.as_str(),"pointer"|"target") {inherited.insert(format!("@{intent}:{name}"),(TypeSpec::Logical,vec![]));}
            if intent.starts_with("@borrowed_descriptor:") {inherited.insert(format!("@borrowed_pointer:{name}"),(TypeSpec::Logical,vec![]));}
        }
    }
    if body
        .iter()
        .any(|s| matches!(s, Stmt::DummyIntent { intent, .. } if intent == "allocatable") || matches!(s, Stmt::VarDecl {kind:TypeSpec::CharacterLength(e),..} if !matches!(e.as_ref(),Expr::Ident(n) if n=="@deferred_character")))
    {
        let stable = stable(body);
        specialize(
            body,
            &mut inherited.clone(),
            &HashSet::new(),
            &mut HashMap::new(),
            &stable,
        )?;
    }
    let readonly: HashSet<_> = body
        .iter()
        .filter_map(|s| match s {
            Stmt::DummyIntent { name, intent } if matches!(intent.as_str(),"parameter"|"intent(in)"|"@heap_readonly") => Some(name.clone()),
            _ => None,
        })
        .collect();
    let mut shapes = inherited.clone();
    for s in body.iter() {
        match s {
            Stmt::ArrayDecl { name, kind, dims } => {
                shapes.insert(name.clone(), (kind.clone(), dims.clone()));
            }
            Stmt::VarDecl { names, kind } => {
                for n in names {
                    shapes.insert(n.clone(), (kind.clone(), vec![]));
                }
            }
            _ => {}
        }
    }
    crate::allocatables::metadata(body,&mut shapes);

    drop(environment_work);
    let vector_work=crate::compile_profile::Work::new("array_calls.vector");
    crate::vector_subscripts::specialize(body,&shapes,procedures.clone(),serial)?;
    drop(vector_work);
    for s in body.iter() {match s {
        Stmt::ArrayDecl{kind,name,dims}=>{shapes.insert(name.clone(),(kind.clone(),dims.clone()));},
        Stmt::VarDecl{kind,names}=>for n in names {shapes.insert(n.clone(),(kind.clone(),vec![]));},_=>{}
    }}
    crate::allocatables::metadata(body,&mut shapes);
    for s in body.iter() {
        if let Stmt::DummyIntent {name,intent}=s {
            if matches!(intent.as_str(),"pointer"|"target") {shapes.insert(format!("@{intent}:{name}"),(TypeSpec::Logical,vec![]));}
        }
    }
    for s in body.iter_mut() {
        if let Some(p) = crate::source_diagnostics::statement_offset(&s) { statement_location.set(Some(p)); }
        // Function calls exposed by binding an assumed-shape wrapper still
        // need their own argument association. Let the alternating function
        // pass evaluate them before capturing the outer call's actuals.
        if matches!(&*s,Stmt::CallSub{name,..} if routines.contains_key(name))
            && function_lower.contains_calls(std::slice::from_ref(&*s)) {
            continue;
        }
        if let Stmt::CallSub { name, args } = s {
            if let Some(r) = routines.get(name) {
                let _work=crate::compile_profile::Work::new("array_calls.inline"); crate::compile_profile::count_inline(name, &r.body);

                if r.elemental { crate::elemental::validate_subroutine(name, &r.params, &r.body)?; }
                if active.contains(name) {
                    bail!("recursive specialized subroutine calls are not yet supported");
                }
                if r.elemental {
                    if let Some(mut expanded)=elemental_array_call(name,args,r,&shapes,&readonly,serial,functions)? {
                        let Stmt::Block {body}=&mut expanded else {unreachable!()};
                        expand(body,&shapes,routines,procedures,functions,function_lower,active,serial)?;
                        *s=expanded;
                        continue;
                    }
                }
                if args.len() > r.params.len() {
                    bail!("too many arguments to `{name}`");
                }
                if let Some(bindings) = extent_module_bindings(r, &shapes) {
                    // Dummy extents are evaluated in the caller, before the
                    // callee binds its module variables: bind them here too.
                    let mut body = bindings;
                    body.push(Stmt::CallSub { name: name.clone(), args: args.clone() });
                    expand(&mut body, &shapes, routines, procedures, functions, function_lower, active, serial)?;
                    *s = Stmt::Block { body };
                    continue;
                }
                if let Some(rewritten) = explicit_view_call(name, args, r, &shapes)? {
                    let mut body = vec![rewritten];
                    expand(&mut body, &shapes, routines, procedures, functions, function_lower, active, serial)?;
                    *s = Stmt::Block { body };
                    continue;
                }
                let optional: HashSet<_> = r
                    .body
                    .iter()
                    .filter_map(|s| match s {
                        Stmt::DummyIntent { name, intent } if intent == "optional" => {
                            Some(name.clone())
                        }
                        _ => None,
                    })
                    .collect();
                let intents: HashMap<_, _> = r
                    .body
                    .iter()
                    .filter_map(|s| match s {
                        Stmt::DummyIntent { name, intent } if intent.starts_with("intent(") => {
                            Some((name.clone(), intent.clone()))
                        }
                        _ => None,
                    })
                    .collect();
                validate_input_writes(
                    &r.body,
                    &intents
                        .iter()
                        .filter_map(|(n, i)| (i == "intent(in)").then_some(n.clone()))
                        .collect(),
                )?;
                let mut local = shapes.clone();
                shadow_declarations(&r.body,&mut local);
                for p in &r.params {for key in ["@pointer","@target","@heap","@extent","@allocated","@axes","@lowers","@axis_limits"] {local.remove(&format!("{key}:{p}"));}}
                for d in &r.body {
                    match d {
                        Stmt::VarDecl { kind, names } => {
                            for n in names {
                                local.insert(n.clone(), (kind.clone(), vec![]));
                            }
                        }
                        Stmt::ArrayDecl { kind, name, dims } => {
                            local.insert(name.clone(), (kind.clone(), dims.clone()));
                        }
                        Stmt::DummyIntent {name,intent} if matches!(intent.as_str(),"pointer"|"target") => {local.insert(format!("@{intent}:{name}"),(TypeSpec::Logical,vec![]));}
                        _ => {}
                    }
                }
                for p in &optional {
                    if !r.params.contains(p) { bail!("OPTIONAL attribute requires a dummy argument `{p}`"); }
                    local.insert(format!("@optional:{p}"),(TypeSpec::Logical,vec![]));
                }
                let mut names = HashMap::new();
                let mut c_views=HashMap::new();
                let mut scalar_views=HashMap::new();
                let mut sequence_views:HashMap<String,SequenceView>=HashMap::new();
                let mut borrowed_widths=HashSet::new();
                let mut absent = HashSet::new();
                let mut prefix = vec![];
                let mut undefine = vec![];
                let mut copy_back = vec![];
                let mut shape_checks = Vec::new();
                let mut explicit_views: Vec<(String,String,TypeSpec,Vec<Expr>,String,Vec<String>)> = Vec::new();
                let mut pointer_views: Vec<(String,String,TypeSpec,Vec<Expr>,String)> = Vec::new();
                let mut dummy_lowers: HashMap<String,Vec<Expr>> = HashMap::new();
                let mut dummy_shape_setup = vec![];
                for (i, p) in r.params.iter().enumerate() {
                    local.remove(&format!("@extent:{p}"));
                    local.remove(&format!("@allocated:{p}"));
                    let Some(actual) = args.get(i) else {
                        if !optional.contains(p) {
                            bail!("missing required argument `{p}` of `{name}`");
                        }
                        absent.insert(p.clone());
                        continue;
                    };
                    let (actual, explicit_view) = match actual {
                        Expr::Call(tag, a) if tag == EXPLICIT_VIEW && a.len() == 1 => (&a[0], true),
                        Expr::Call(tag, a) if tag == EXPLICIT_SAME && a.len() == 1 => (&a[0], false),
                        _ => (actual, false),
                    };
                    let recovered_actual = if r.body.iter().any(|s| matches!(s,
                        Stmt::DummyIntent {name, intent} if name == p && intent == "allocatable")) {
                        crate::allocatables::whole_storage_view(actual, &shapes)
                    } else { None };
                    let actual = recovered_actual.as_ref().unwrap_or(actual);
                    // TRIM has a runtime length, not the default CHARACTER
                    // length one. Capture its operand once and carry its logical
                    // length separately from the bounded storage capacity.
                    let mut trimmed = None;
                    if let Expr::Call(n, values) = actual {
                        if n == "trim" && values.len() == 1
                            && intents.get(p).is_some_and(|intent| intent == "intent(in)")
                            && matches!(local.get(p), Some((TypeSpec::CharacterAssumed, dims)) if dims.is_empty()) {
                            if let TypeSpec::Character(width) = scalar_actual_kind(&values[0], &shapes)? {
                                *serial += 1;
                                let value = format!("@trim_actual_{serial}");
                                let length = format!("@trim_length_{serial}");
                                let kind = TypeSpec::Character(Some(width.unwrap_or(1)));
                                prefix.push(Stmt::VarDecl {kind:kind.clone(),names:vec![value.clone()]});
                                prefix.push(Stmt::Assign {name:value.clone(),value:values[0].clone()});
                                prefix.push(Stmt::VarDecl {kind:TypeSpec::Integer(Some(8)),names:vec![length.clone()]});
                                prefix.push(Stmt::Assign {name:length.clone(),value:Expr::Call("len_trim".into(),vec![Expr::Ident(value.clone())])});
                                shapes.insert(value.clone(), (kind, vec![]));
                                shapes.insert(format!("@character_spec_length:{value}"), (TypeSpec::Integer(Some(8)), vec![Expr::Ident(length)]));
                                trimmed = Some(Expr::Ident(value));
                            }
                        }
                    }
                    let actual = trimmed.as_ref().unwrap_or(actual);
                    let (mut kind, dims) = local
                        .get(p)
                        .context("dummy argument must be declared")?
                        .clone();
                    let assumed_shape=crate::c_interop::assumed_shape(&dims);
                    let explicit_lower=assumed_shape && dims.iter().any(|d|matches!(d,Expr::Call(n,_) if n=="@declared_bounds"));
                    if explicit_lower {
                        dummy_lowers.insert(p.clone(),dims.iter().map(|d|match d {
                            Expr::Call(_,a)=>a[0].clone(),_=>Expr::IntLit("1".into()),
                        }).collect());
                    }
                    let assumed_character=dims.is_empty() && matches!(kind,TypeSpec::CharacterAssumed);
                    if r.elemental || (dims.is_empty() && matches!(kind,TypeSpec::Character(_) | TypeSpec::CharacterAssumed)) {
                        let mut actual_kind = scalar_actual_kind(actual, &shapes)?;
                        // A length known only at run time: a nominal length
                        // truncated the dummy, as to one character.
                        if matches!(kind, TypeSpec::CharacterAssumed) && matches!(actual_kind, TypeSpec::Character(_))
                            && runtime_character_length(actual, &shapes) {
                            actual_kind = crate::ast::character_length(Expr::Ident("@deferred_character".into()));
                        }
                        if let TypeSpec::Character(length) = actual_kind {
                            match kind {
                                TypeSpec::CharacterAssumed => kind = TypeSpec::Character(length),
                                // An actual may be longer than a fixed-length dummy,
                                // which is associated with its leading characters.
                                TypeSpec::Character(expected) if expected.unwrap_or(1) <= length.unwrap_or(1) => {},
                                _ => bail!("type or CHARACTER length mismatch for dummy `{p}`"),
                            }
                        } else if crate::substrings::deferred(&actual_kind) && matches!(kind, TypeSpec::CharacterAssumed) {
                            // The dummy has the runtime length of the actual.
                            kind = actual_kind;
                        } else if !matches!((&kind,&actual_kind),(TypeSpec::Integer(a),TypeSpec::Integer(b)) if a.unwrap_or(4)==b.unwrap_or(4)) && kind != actual_kind {
                            bail!("type mismatch for dummy `{p}`");
                        }
                    }
                    if explicit_view {
                        // The dummy becomes a borrowed POINTER over the
                        // actual's storage and initialization flags, with the
                        // dummy's own bounds; its descriptor is completed once
                        // all actuals are associated.
                        let Expr::Ident(a)=actual else {bail!("explicit-shape view of `{p}` requires a whole array");};
                        *serial+=1;
                        let view=format!("@explicit_view_{serial}");
                        let field=|f:&str|format!("{view}_{f}");
                        let mut fields:Vec<String>=["data","flags","name","state","origin"].iter().map(|f|field(f)).collect();
                        for axis in 0..dims.len() {
                            for f in ["lower","extent","stride"] {fields.push(field(&format!("{f}{axis}")));}
                        }
                        prefix.push(Stmt::VarDecl{kind:TypeSpec::Integer(Some(8)),names:fields.clone()});
                        prefix.push(Stmt::CallSub{name:"@ptr_bind".into(),args:fields[..3].iter().map(|f|Expr::Ident(f.clone())).chain([Expr::Ident(a.clone())]).collect()});
                        prefix.push(Stmt::Assign{name:fields[3].clone(),value:Expr::IntLit("1".into())});
                        prefix.push(Stmt::Assign{name:fields[4].clone(),value:Expr::IntLit("0".into())});
                        let deferred=vec![Expr::Ident("@deferred_extent".into());dims.len()];
                        local.insert(p.clone(),(kind.clone(),deferred.clone()));
                        local.insert(format!("@pointer:{p}"),(TypeSpec::Logical,vec![]));
                        local.insert(view.clone(),(kind.clone(),deferred.clone()));
                        local.insert(format!("@pointer:{view}"),(TypeSpec::Logical,vec![]));
                        local.insert(format!("@borrowed_pointer:{view}"),(TypeSpec::Logical,vec![]));
                        names.insert(p.clone(),view.clone());
                        explicit_views.push((p.clone(),view,kind.clone(),dims.clone(),a.clone(),fields));
                        continue;
                    }
                    local.insert(p.clone(),(kind.clone(),dims.clone()));
                    if assumed_character || !dims.is_empty() && matches!(kind,TypeSpec::CharacterAssumed) {
                        if let Expr::Ident(actual)=actual {
                            if let Some(value)=shapes.get(&format!("@character_spec_length:{actual}")) {
                                local.insert(format!("@character_spec_length:{p}"),value.clone());
                            }
                        }
                    }
                    let intent = intents.get(p).map(String::as_str).unwrap_or("");
                    // An array dummy without INTENT may be associated with an
                    // expression, such as an array constructor, when the
                    // procedure does not define it: it is then an input.
                    let intent = if intent.is_empty() && !dims.is_empty() && !crate::external_calls::defines(&r.body, p)
                        && !matches!(actual, Expr::Ident(a) if shapes.get(a).is_some_and(|(_,d)|!d.is_empty()))
                        && !r.body.iter().any(|s|matches!(s,Stmt::DummyIntent{name,intent} if name==p && matches!(intent.as_str(),"pointer"|"allocatable"))) {"intent(in)"} else {intent};
                    if local.contains_key(&format!("@pointer:{p}")) {
                        let Expr::Ident(a)=actual else {bail!("POINTER dummy `{p}` requires a POINTER variable");};
                        if !shapes.contains_key(&format!("@pointer:{a}")) {bail!("POINTER dummy `{p}` requires a POINTER actual");}
                        let (actual_kind,actual_dims)=shapes.get(a).context("undeclared POINTER actual")?;
                        if !crate::pointers::same_kind(actual_kind,&kind) || actual_dims.len()!=dims.len() {bail!("type or rank mismatch for POINTER dummy `{p}`");}
                        if intent=="intent(in)" {bail!("INTENT(IN) POINTER dummy arguments are not yet supported");}
                        names.insert(p.clone(),a.clone());
                        if intent=="intent(out)" {undefine.push(Stmt::CallSub{name:"@nullify".into(),args:vec![actual.clone()]});}
                        continue;
                    }
                    let pointer_actual=matches!(actual,Expr::Ident(a) if shapes.contains_key(&format!("@pointer:{a}")));
                    let c_adapter=r.body.iter().any(|s|matches!(s,Stmt::DummyIntent{name,intent} if name==crate::c_interop::IMPORT && intent=="true") || matches!(s,Stmt::CallSub{name,..} if name=="@c_invoke"));
                    let c_array=!dims.is_empty() && c_adapter;
                    // A writable explicit-shape dummy of a POINTER actual, such
                    // as an entry point's borrowed dummy passed on, is itself
                    // a POINTER associated with the actual: it shares the
                    // actual's storage, strides and initialization flags.
                    if pointer_actual && !c_adapter && intent!="intent(in)" {
                        let Expr::Ident(a)=actual else {unreachable!()};
                        if let Some((dummy_kind,dummy_dims))=viewable_dummy(p,r).filter(|(k,d)|shapes.get(a).is_some_and(|(ak,ad)|ad.len()==d.len() && crate::pointers::same_kind(ak,k))) {
                            *serial+=1;
                            let view=format!("@pointer_view_{serial}");
                            let deferred=vec![Expr::Ident("@deferred_extent".into());dummy_dims.len()];
                            local.insert(p.clone(),(dummy_kind.clone(),deferred.clone()));
                            local.insert(format!("@pointer:{p}"),(TypeSpec::Logical,vec![]));
                            local.insert(view.clone(),(dummy_kind.clone(),deferred));
                            local.insert(format!("@pointer:{view}"),(TypeSpec::Logical,vec![]));
                            names.insert(p.clone(),view.clone());
                            pointer_views.push((p.clone(),view,dummy_kind,dummy_dims,a.clone()));
                            continue;
                        }
                    }
                    // A scalar POINTER actual, such as an entry point's dummy,
                    // is read and written through its target by name.
                    let scalar_pointer=pointer_actual && dims.is_empty()
                        && matches!(kind,TypeSpec::Integer(_)|TypeSpec::Real|TypeSpec::DoublePrecision|TypeSpec::Logical)
                        && matches!(actual,Expr::Ident(a) if shapes.get(a).is_some_and(|(_,d)|d.is_empty()))
                        && !r.body.iter().any(|s|matches!(s,Stmt::DummyIntent{name,intent} if name==p && matches!(intent.as_str(),"allocatable"|"value")));
                    if pointer_actual && !scalar_pointer && !c_adapter && (intent!="intent(in)" || dims.is_empty() || r.body.iter().any(|s|matches!(s,Stmt::DummyIntent{name,intent} if name==p&&intent=="allocatable"))) {bail!("POINTER actuals currently require POINTER dummy arguments");}
                    let pointer_target=local.contains_key(&format!("@target:{p}")) && r.body.iter().any(|s|matches!(s,Stmt::DummyIntent{name,intent} if intent=="pointer" && r.params.contains(name)));
                    if pointer_target && !matches!(actual,Expr::Ident(a) if shapes.contains_key(&format!("@target:{a}"))) {bail!("escaping POINTER association requires a TARGET actual for `{p}`");}
                    if intent != "intent(in)"
                        && matches!(actual,Expr::Ident(n) | Expr::Index(n,_) | Expr::Call(n,_) | Expr::Section{name:n,..} if readonly.contains(n))
                    {
                        bail!("cannot pass PARAMETER or INTENT(IN) variable as writable argument `{p}`");
                    }
                    if c_array && crate::c_interop::assumed_shape(&dims) {
                        let view=match actual {
                            Expr::Ident(n)=>shapes.get(n).map(|(k,d)| {
                                let rank=runtime_actual_axes(actual,&shapes).or_else(||crate::allocatables::axes(n,&shapes)).map_or(d.len(),|a|a.len());
                                (n,k,rank)
                            }),
                            Expr::Section{name,..}=>shapes.get(name).map(|(k,_)|(name,k,1)),
                            Expr::Call(n,a)|Expr::Index(n,a)=>shapes.get(n).filter(|(_,d)|!d.is_empty()).map(|(k,_)|{
                                let rank=a.iter().filter(|a|matches!(a,Expr::Section{..}) || matches!(a,Expr::Call(n,_) if n=="@section_subscript")).count();
                                (n,k,rank)
                            }),
                            _=>None,
                        };
                        if let Some((_,actual_kind,rank))=view {
                            if !crate::pointers::same_kind(actual_kind,&kind) || rank!=dims.len() {bail!("type or rank mismatch for C descriptor dummy `{p}`");}
                            *serial+=1;let anchor=format!("@c_view_actual_{serial}");
                            names.insert(p.clone(),anchor.clone());c_views.insert(anchor,actual.clone());continue;
                        }
                    }
                    if pointer_actual && c_array {
                        // The C adapter binds this view directly. Do not read
                        // or pack an assumed-size actual whose extent is unknown.
                        let Expr::Ident(a)=actual else {unreachable!()};
                        let (actual_kind,actual_dims)=&shapes[a];
                        if !crate::pointers::same_kind(actual_kind,&kind) || actual_dims.len()!=dims.len() {
                            bail!("type or rank mismatch for C array dummy `{p}`");
                        }
                        names.insert(p.clone(),a.clone());continue;
                    }
                    if !dims.is_empty() {
                        let allocatable=r.body.iter().any(|s|matches!(s,Stmt::DummyIntent {name,intent} if name==p && intent=="allocatable"));
                        if allocatable {
                            if let Expr::Ident(a)=actual {
                                if let (Some((_,formal)),Some((_,actual_width)))=(local.get(&format!("@character_spec_length:{p}")),shapes.get(&format!("@character_spec_length:{a}"))) {
                                    if let (Some(Expr::Ident(formal)),Some(Expr::Ident(actual_width)))=(formal.first(),actual_width.first()) {
                                        names.insert(formal.clone(),format!("{}{actual_width}",crate::heap::BORROWED_FIELD));
                                        borrowed_widths.insert(formal.clone());
                                    }
                                }
                            }
                        }
                        if allocatable && !matches!(actual,Expr::Ident(_)) {bail!("ALLOCATABLE dummy `{p}` requires an ALLOCATABLE variable");}
                        // Sequence association: a rank-one dummy receives an
                        // array element and the elements after it, or a whole
                        // array of another rank, without a copy.
                        let pointer=r.body.iter().any(|s|matches!(s,Stmt::DummyIntent{name,intent} if name==p && intent=="pointer"));
                        let element=match actual {
                            Expr::Call(n,subscripts)|Expr::Index(n,subscripts) if shapes.get(n).is_some_and(|(_,d)|d.len()==subscripts.len())
                                && subscripts.iter().all(|e|!matches!(e,Expr::Section{..}) && !matches!(e,Expr::Call(t,_) if t.starts_with("@section") || t.starts_with("@vector"))
                                    && crate::vector_subscripts::argument_expression_shape(e,&shapes,functions).ok().flatten().is_none_or(|(_,axes)|axes.is_empty())) =>
                                Some((n.clone(),subscripts.clone())),
                            Expr::Ident(n) if shapes.get(n).is_some_and(|(_,d)|d.len()>1) => Some((n.clone(),vec![])),
                            _ => None,
                        };
                        if let (Some((array,subscripts)),false,false,1,false)=(element,allocatable,pointer,dims.len(),assumed_shape) {
                            if let Some((lowers,extents))=sequence_axes(&array,&shapes).filter(|_|crate::pointers::same_kind(&shapes[&array].0,&kind)) {
                                let capture=|value:Expr,stem:&str,prefix:&mut Vec<Stmt>,serial:&mut usize|->Expr {
                                    if crate::parameters::integer_constant(&value).is_ok() {return value;}
                                    *serial+=1;let temp=format!("@sequence_{stem}_{serial}");
                                    prefix.push(Stmt::VarDecl{kind:TypeSpec::Integer(Some(8)),names:vec![temp.clone()]});
                                    prefix.push(Stmt::Assign{name:temp.clone(),value});
                                    Expr::Ident(temp)
                                };
                                let rank=extents.len();
                                let lowers:Vec<Expr>=lowers.into_iter().map(|l|capture(l,"lower",&mut prefix,serial)).collect();
                                let extents:Vec<Expr>=extents.into_iter().enumerate().map(|(axis,e)|if axis+1==rank {e} else {capture(e,"extent",&mut prefix,serial)}).collect();
                                let bin=|op,a:Expr,b:Expr|Expr::Bin(op,Box::new(a),Box::new(b));
                                let mut offset=Expr::IntLit("0".into());
                                let mut stride:Option<Expr>=None;
                                for (axis,subscript) in subscripts.into_iter().enumerate() {
                                    let position=bin(BinOp::Sub,subscript,lowers[axis].clone());
                                    let term=match &stride {Some(s)=>bin(BinOp::Mul,position,s.clone()),None=>position};
                                    offset=bin(BinOp::Add,offset,term);
                                    stride=Some(match stride {Some(s)=>bin(BinOp::Mul,s,extents[axis].clone()),None=>extents[axis].clone()});
                                }
                                let offset=capture(offset,"offset",&mut prefix,serial);
                                let lower=match &dims[0] {Expr::Call(n,a) if n=="@declared_bounds" && a.len()==2=>a[0].clone(),_=>Expr::IntLit("1".into())};
                                *serial+=1;let alias=format!("@sequence_view_{serial}");
                                names.insert(p.clone(),alias.clone());
                                local.insert(p.clone(),(kind.clone(),dims.clone()));
                                sequence_views.insert(alias,SequenceView{array,lowers,extents,offset,lower});
                                continue;
                            }
                        }
                        let mut captured=actual.clone();
                        // Multidimensional and pointer expressions need their
                        // active shape, not a flat constant-bound reduction
                        // buffer. Evaluate them into owned array storage.
                        let pointer_expression=pointer_array_actual(&captured,&shapes);
                        if intent=="intent(in)" && (pointer_expression || matches!(&captured,Expr::Bin(..)|Expr::Un(..)|Expr::Call(..))) {
                            if let Some((kind,axes))=crate::vector_subscripts::argument_expression_shape(&captured,&shapes,functions)? {
                                if (axes.len()>1 || pointer_expression && !axes.is_empty()) && matches!(kind,TypeSpec::Integer(_)|TypeSpec::Real|TypeSpec::DoublePrecision|TypeSpec::Logical) {
                                    *serial+=1;let temp=format!("@array_call_expression_{serial}");
                                    if axes.iter().all(|e|crate::parameters::integer_constant(e).is_ok()) {
                                        prefix.push(Stmt::ArrayDecl{kind:kind.clone(),name:temp.clone(),dims:axes.clone()});
                                        shapes.insert(temp.clone(),(kind,axes));
                                    } else {
                                        crate::heap::unallocated_result(kind,temp.clone(),axes.len(),&mut prefix,&mut shapes)?;
                                        prefix.push(Stmt::CallSub{name:"@allocate".into(),args:vec![Expr::Call(temp.clone(),axes)]});
                                    }
                                    prefix.push(Stmt::Assign{name:temp.clone(),value:captured});
                                    captured=Expr::Ident(temp);
                                }
                            }
                        }
                        // This is an optional rank hint, not expression validation.
                        // Runtime sections and generated selectors are checked by
                        // the materializer below and need not have a fixed shape.
                        let expression_shape=crate::multidim::fixed_actual_shape(actual,&shapes).ok().flatten();
                        let (actual_kind,actual_dims,length) = if let Expr::Ident(a)=&captured {
                            let (k,d)=shapes.get(a).with_context(||format!("undeclared array argument `{a}` for dummy `{p}` in `{name}`"))?;
                            (k.clone(),d.clone(),crate::allocatables::length(a,&shapes))
                        } else {
                            if intent!="intent(in)" {bail!("writable array dummy `{p}` requires a whole-array actual argument");}
                            if crate::constructors::delayed(&captured) {
                                bail!("runtime-bound array constructor arguments are not yet supported for `{p}`");
                            }
                            let start=prefix.len();
                            let (k,capacity,length)=if matches!(kind,TypeSpec::Character(_)|TypeSpec::CharacterAssumed) {
                                character_constructor(&mut captured,&shapes,&mut prefix,serial)?.context("CHARACTER array dummy currently requires a whole array or scalar-element constructor")?
                            } else {
                                // Expose active runtime extents before materializing
                                // expressions; heap backing dimensions are placeholders.
                                fn views(e: &mut Expr, shapes: &Shapes) -> Result<()> {
                                    if let Expr::Call(n,args)=e {
                                        if matches!(n.as_str(),"size"|"shape"|"lbound"|"ubound"|"allocated"|"kind"|"len") {
                                            if let Some(value)=crate::allocatables::inquiry(n,args,shapes)? {*e=value;return Ok(());}
                                        }
                                    }
                                    match e {
                                        Expr::Ident(n) if crate::allocatables::length(n,shapes).is_some()=>*e=crate::allocatables::view(n,shapes),
                                        Expr::Call(n,_) if n=="@packed_view"=>{},
                                        Expr::Call(_,args)|Expr::Index(_,args)=>for arg in args {views(arg,shapes)?;},
                                        Expr::Bin(_,a,b)=>{views(a,shapes)?;views(b,shapes)?;},
                                        Expr::Un(_,a)=>views(a,shapes)?,_=>{}
                                    }
                                    Ok(())
                                }
                                views(&mut captured,&shapes)?;
                                // Copy fixed sections with a loop, not one AST node per element.
                                let index=format!("@call_section_index_{}",*serial+1);
                                if let Some((count,value))=crate::multidim::fixed_section_element(&captured,&Expr::Ident(index.clone()),&shapes)? {
                                    let (Expr::Call(source,_)|Expr::Index(source,_))=&captured else {unreachable!()};
                                    let section_kind=shapes[source].0.clone();
                                    *serial+=1;
                                    let temp=format!("@call_section_{serial}");
                                    let dims=vec![Expr::IntLit(count.to_string())];
                                    prefix.push(Stmt::ArrayDecl{kind:section_kind.clone(),name:temp.clone(),dims:dims.clone()});
                                    if count>0 {
                                        prefix.push(Stmt::VarDecl{kind:TypeSpec::Integer(Some(8)),names:vec![index.clone()]});
                                        prefix.push(Stmt::Do{var:index.clone(),start:Expr::IntLit("1".into()),end:Expr::IntLit(count.to_string()),body:vec![Stmt::AssignIndex{name:temp.clone(),indices:vec![Expr::Ident(index)],value}]});
                                    }
                                    shapes.insert(temp.clone(),(section_kind,dims));
                                    captured=Expr::Ident(temp);
                                }
                                crate::reductions::argument_with_elementals(&mut captured,&shapes,&mut prefix,serial,functions)?
                            };
                            for s in &prefix[start..] {match s {
                                Stmt::ArrayDecl {kind,name,dims}=>{shapes.insert(name.clone(),(kind.clone(),dims.clone()));},
                                Stmt::VarDecl {kind,names}=>for n in names {shapes.insert(n.clone(),(kind.clone(),vec![]));},_=>{}
                            }}
                            crate::allocatables::metadata(&prefix[start..],&mut shapes);
                            if let Expr::Call(tag,values)=&captured {
                                if tag=="@packed_view" && matches!(k,TypeSpec::Integer(_)|TypeSpec::Real|TypeSpec::DoublePrecision|TypeSpec::Logical) && crate::parameters::integer_constant(&length).is_err()
                                    && matches!(&values[0],Expr::Ident(n) if !shapes.contains_key(&format!("@heap:{n}"))) {
                                    // A bounded expression buffer has capacity,
                                    // not the active argument shape. Give the
                                    // actual its own descriptor before binding
                                    // a callee which may forward it again.
                                    *serial+=1;let temp=format!("@array_call_view_{serial}");let index=format!("{temp}_index");
                                    let element=crate::reductions::argument_element(&captured,&Expr::Ident(index.clone()),&shapes)?;
                                    crate::heap::unallocated_result(k.clone(),temp.clone(),1,&mut prefix,&mut shapes)?;
                                    prefix.push(Stmt::CallSub{name:"@allocate".into(),args:vec![Expr::Call(temp.clone(),vec![length.clone()])]});
                                    prefix.push(Stmt::VarDecl{kind:TypeSpec::Integer(Some(8)),names:vec![index.clone()]});
                                    prefix.push(Stmt::Do{var:index.clone(),start:Expr::IntLit("1".into()),end:length.clone(),body:vec![Stmt::AssignIndex{name:temp.clone(),indices:vec![Expr::Ident(index)],value:element}]});
                                    captured=Expr::Ident(temp.clone());
                                    (k,shapes[&temp].1.clone(),crate::allocatables::length(&temp,&shapes))
                                } else {
                                    let length=if crate::parameters::integer_constant(&length).ok()==Some(capacity) {None} else {Some(length)};
                                    (k,vec![Expr::IntLit(capacity.to_string())],length)
                                }
                            } else {
                            // Statically sized expressions need no runtime view descriptor.
                            let length=if crate::parameters::integer_constant(&length).ok()==Some(capacity) {None} else {Some(length)};
                            (k,vec![Expr::IntLit(capacity.to_string())],length)
                            }
                        };
                        let a=match &captured {Expr::Ident(a)=>a.clone(),Expr::Call(n,v) if n=="@packed_view"=>if let Expr::Ident(a)=&v[0] {a.clone()} else {bail!("array view requires materialized storage");},_=>bail!("array dummy `{p}` requires a materialized array argument")};
                        if matches!(kind,TypeSpec::CharacterAssumed) {
                            if let Some(value)=shapes.get(&format!("@character_spec_length:{a}")) {local.insert(format!("@character_spec_length:{p}"),value.clone());}
                        }
                        let mut runtime_axes=runtime_actual_axes(actual,&shapes).or_else(||crate::allocatables::axes(&a,&shapes));
                        if runtime_axes.is_none() && actual_dims.len()==1 {
                            if let Some(shape)=expression_shape.filter(|s|s.len()>1) {
                                let mut axes=vec![];
                                for extent in shape {
                                    *serial+=1;let field=format!("@array_call_shape_{serial}");
                                    prefix.push(Stmt::VarDecl{kind:TypeSpec::Integer(Some(8)),names:vec![field.clone()]});
                                    prefix.push(Stmt::Assign{name:field.clone(),value:Expr::IntLit(extent.to_string())});
                                    axes.push(Expr::Ident(field));
                                }
                                runtime_axes=Some(axes);
                            }
                        }
                        if !allocatable && matches!(kind,TypeSpec::Integer(_)|TypeSpec::Real|TypeSpec::DoublePrecision|TypeSpec::Logical) && runtime_axes.is_none() && actual_dims.len()==1 {
                            if let Some(length)=&length {
                                *serial+=1;let extent=format!("@array_call_active_extent_{serial}");
                                prefix.push(Stmt::VarDecl{kind:TypeSpec::Integer(Some(8)),names:vec![extent.clone()]});
                                prefix.push(Stmt::Assign{name:extent.clone(),value:length.clone()});
                                runtime_axes=Some(vec![Expr::Ident(extent)]);
                            }
                        }
                        if allocatable && runtime_axes.is_some() && !shapes.contains_key(&format!("@heap:{a}")) {bail!("numeric ALLOCATABLE dummy `{p}` requires a heap descriptor");}
                        if matches!(kind, TypeSpec::CharacterAssumed) && matches!(actual_kind, TypeSpec::Character(_)) {
                            kind = actual_kind.clone();
                        }
                        if !crate::pointers::same_kind(&actual_kind,&kind) || runtime_axes.as_ref().map_or(actual_dims.len(),Vec::len) != dims.len() {
                            bail!("type or rank mismatch for `{p}`");
                        }
                        if !assumed_shape
                        {
                            if runtime_axes.is_none() && dims.iter().zip(&actual_dims).any(|(a, b)| {
                                crate::parameters::integer_constant(a)
                                    .ok()
                                    .zip(crate::parameters::integer_constant(b).ok())
                                    .is_some_and(|(a, b)| a != b)
                            }) {
                                bail!("explicit-shape dummy `{p}` currently requires an exactly matching extent");
                            }
                            let actual_axes=runtime_axes.as_ref().unwrap_or(&actual_dims);
                            for (formal,actual) in dims.iter().zip(actual_axes) {
                                if crate::c_interop::assumed_extent(formal) {continue;}
                                shape_checks.push((p.clone(),formal.clone(),actual.clone()));
                            }
                        }
                        if explicit_lower && runtime_axes.is_none() {
                            // Even fixed actuals need a dummy-local descriptor
                            // when their logical lower bounds are rebased.
                            let mut axes=vec![];
                            for extent in &actual_dims {
                                *serial+=1;let axis=format!("@dummy_extent_{serial}");
                                dummy_shape_setup.push(Stmt::VarDecl{kind:TypeSpec::Integer(Some(8)),names:vec![axis.clone()]});
                                dummy_shape_setup.push(Stmt::Assign{name:axis.clone(),value:extent.clone()});
                                axes.push(Expr::Ident(axis));
                            }
                            runtime_axes=Some(axes);
                        }
                        if let Some(axes)=runtime_axes {
                            if !allocatable {if let Some(flag)=crate::allocatables::allocated(&a,&shapes) {prefix.push(Stmt::If{cond:Expr::Un(crate::ast::UnOp::Not,Box::new(flag)),then_body:vec![Stmt::CallSub{name:"@error_stop".into(),args:vec![Expr::Str(format!("unallocated actual for `{p}`"))]}],else_body:None});}}
                            local.insert(format!("@axes:{p}"),(TypeSpec::Integer(Some(8)),axes));
                        }
                        local.insert(p.clone(), (kind, actual_dims.clone()));
                        if let Some(length)=length {local.insert(format!("@extent:{p}"),(TypeSpec::Integer(None),vec![length]));}
                        if allocatable {
                            let flag=crate::allocatables::allocated(&a,&shapes).context("ALLOCATABLE dummy requires an ALLOCATABLE actual")?;
                            local.insert(format!("@allocated:{p}"),(TypeSpec::Logical,vec![flag.clone()]));
                            if shapes.contains_key(&format!("@heap:{a}")) {
                                local.insert(format!("@heap:{p}"),(TypeSpec::Logical,vec![]));
                                if let Some(lower)=crate::allocatables::lowers(&a,&shapes){local.insert(format!("@lowers:{p}"),(TypeSpec::Integer(Some(8)),lower));}
                                crate::heap::borrow_fields(p,&mut local);
                            }
                            if intent=="intent(out)" {
                                if shapes.contains_key(&format!("@heap:{a}")) {
                                    undefine.push(Stmt::If{cond:flag,then_body:vec![Stmt::CallSub{name:"@deallocate".into(),args:vec![Expr::Ident(a.clone())]}],else_body:None});
                                }else{
                                    if let Expr::Ident(flag)=flag {undefine.push(Stmt::Assign {name:flag,value:Expr::Logical(false)});}
                                    if let Some(Expr::Ident(len))=crate::allocatables::length(&a,&shapes) {undefine.push(Stmt::Assign {name:len,value:Expr::IntLit("0".into())});}
                                }
                            }
                        }
                        names.insert(p.clone(), a.clone());
                        if !allocatable {
                            if let Some(flag)=crate::allocatables::allocated(&a,&shapes) {
                                prefix.push(Stmt::If {cond:Expr::Un(crate::ast::UnOp::Not,Box::new(flag)),then_body:vec![Stmt::CallSub {name:"@error_stop".into(),args:vec![Expr::Str(format!("unallocated array `{a}` passed as an input argument"))]}],else_body:None});
                            }
                        }
                        if intent == "intent(out)" {
                            undefine.push(Stmt::CallSub {
                                name: "@undefine".into(),
                                args: vec![actual.clone()],
                            });
                        }
                    } else if pointer_target {
                        let Expr::Ident(a)=actual else {bail!("pointer TARGET requires a variable");};
                        if shapes.get(a).is_none_or(|(k,d)| *k!=kind || !d.is_empty()) {bail!("type or rank mismatch for TARGET dummy `{p}`");}
                        names.insert(p.clone(),a.clone());
                    } else if intent == "intent(in)" && r.body.iter().any(|s|matches!(s,
                        Stmt::DummyIntent{name,intent} if name==p && (intent==crate::concurrent_reduce::parallel::READONLY_CAPTURE
                            || intent==crate::optional::BORROW_INPUT && matches!(actual,Expr::Ident(_))))) {
                        // Borrow proven read-only captures and optional scalar
                        // variables without an eager value copy. Guarded reads
                        // retain their original initialization flags.
                        let Expr::Ident(actual)=actual else {bail!("parallel read-only capture requires storage");};
                        names.insert(p.clone(),actual.clone());
                    } else if intent == "intent(in)" && !(r.body.iter().any(|s|matches!(s,Stmt::DummyIntent{name,intent} if name==p && intent==crate::optional::BORROW_INPUT))
                        && matches!(actual,Expr::Call(n,_)|Expr::Index(n,_) if shapes.get(n).is_some_and(|(_,d)|!d.is_empty()))) {
                        *serial += 1;
                        let temp = format!("@array_call_input_{serial}");
                        crate::source_diagnostics::record_generated_name(&temp, p);
                        // A copy of runtime length, of a deferred-length actual.
                        if crate::substrings::deferred(&kind) {
                            prefix.push(Stmt::DummyIntent { name: temp.clone(), intent: "allocatable".into() });
                        }
                        if kind == TypeSpec::Character(Some(crate::substrings::MAX_EXPRESSION_LENGTH)) {
                            if let Some((_,length))=local.get(&format!("@character_spec_length:{p}")) {
                                if let Some(Expr::Ident(length))=length.first() {
                                    prefix.push(Stmt::DummyIntent{name:temp.clone(),intent:format!("@character_spec_length:{length}")});
                                    prefix.push(Stmt::CallSub{name:"@automatic_character".into(),args:vec![Expr::Ident(temp.clone())]});
                                }
                            }
                        }
                        prefix.push(Stmt::VarDecl {
                            kind,
                            names: vec![temp.clone()],
                        });
                        prefix.push(Stmt::Assign {
                            name: temp.clone(),
                            value: actual.clone(),
                        });
                        names.insert(p.clone(), temp);
                    } else if !r.elemental && matches!(actual, Expr::Call(n, _) | Expr::Index(n, _) if shapes.get(n).is_some_and(|(_,d)| !d.is_empty())) {
                        let (Expr::Call(array,indices) | Expr::Index(array,indices))=actual else {unreachable!()};
                        let mut captured=vec![];
                        for index in indices {
                            *serial+=1;
                            let temporary=format!("@scalar_view_index_{serial}");
                            prefix.push(Stmt::VarDecl{kind:TypeSpec::Integer(Some(8)),names:vec![temporary.clone()]});
                            prefix.push(Stmt::Assign{name:temporary.clone(),value:index.clone()});
                            captured.push(Expr::Ident(temporary));
                        }
                        *serial+=1;
                        let alias=format!("@scalar_view_{serial}");
                        let view=Expr::Index(array.clone(),captured);
                        if intent=="intent(out)" {undefine.push(Stmt::CallSub{name:"@undefine".into(),args:vec![view.clone()]});}
                        names.insert(p.clone(),alias.clone());
                        scalar_views.insert(alias,view);
                    } else if r.elemental && matches!(actual, Expr::Call(n, _) | Expr::Index(n, _) if shapes.get(n).is_some_and(|(_,d)| !d.is_empty())) {
                        // A flattened record element passes writable component
                        // storage. Capture subscripts once, without reading OUT.
                        let (Expr::Call(array,indices) | Expr::Index(array,indices)) = actual else { unreachable!() };
                        let mut captured = vec![];
                        for index in indices {
                            *serial += 1;
                            let temp = format!("@elemental_subscript_{serial}");
                            prefix.push(Stmt::VarDecl {kind:TypeSpec::Integer(None),names:vec![temp.clone()]});
                            prefix.push(Stmt::Assign {name:temp.clone(),value:index.clone()});
                            captured.push(Expr::Ident(temp));
                        }
                        *serial += 1;
                        let temp = format!("@elemental_component_{serial}");
                        prefix.push(Stmt::VarDecl {kind,names:vec![temp.clone()]});
                        if intent != "intent(out)" {
                            prefix.push(Stmt::Assign {name:temp.clone(),value:Expr::Index(array.clone(),captured.clone())});
                        }
                        copy_back.push(Stmt::AssignIndex {name:array.clone(),indices:captured,value:Expr::Ident(temp.clone())});
                        names.insert(p.clone(),temp);
                    } else if intent.is_empty() && dims.is_empty() && !matches!(actual, Expr::Ident(_)) {
                        // A dummy without INTENT may be associated with an
                        // expression if the procedure does not define it, so it
                        // gets a copy of the value, as an INTENT(IN) dummy would.
                        *serial += 1;
                        let temp = format!("@expression_actual_{serial}");
                        prefix.push(Stmt::VarDecl { kind, names: vec![temp.clone()] });
                        prefix.push(Stmt::Assign { name: temp.clone(), value: actual.clone() });
                        names.insert(p.clone(), temp);
                    } else {
                        let Expr::Ident(a) = actual else {
                            bail!("writable dummy `{p}` requires a variable");
                        };
                        names.insert(p.clone(), a.clone());
                        if intent == "intent(out)" {
                            undefine.push(Stmt::CallSub {
                                name: "@undefine".into(),
                                args: vec![actual.clone()],
                            });
                        }
                    }
                }
                // Bounds are in the dummy scope. Capture all scalar actuals
                // before evaluating them, including dummies listed after an array.
                for (param,mut formal,actual) in shape_checks {
                    crate::subroutines::expr(&mut formal,&names);
                    prefix.push(Stmt::If{cond:Expr::Bin(crate::ast::BinOp::Ne,Box::new(formal),Box::new(actual)),then_body:vec![Stmt::CallSub{name:"@error_stop".into(),args:vec![Expr::Str(format!("explicit-shape dummy `{param}` requires a matching actual shape"))]}],else_body:None});
                }
                for (p,_,_,dims,actual,fields) in &explicit_views {
                    let id=|n:&String|Expr::Ident(n.clone());
                    let bin=|op,a:Expr,b:Expr|Expr::Bin(op,Box::new(a),Box::new(b));
                    let mut stride=Expr::IntLit("1".into());
                    for (axis,d) in dims.iter().enumerate() {
                        let (mut lower,mut extent)=explicit_bounds(d);
                        crate::subroutines::expr(&mut lower,&names);
                        crate::subroutines::expr(&mut extent,&names);
                        let [l,e,st]=[&fields[5+3*axis],&fields[6+3*axis],&fields[7+3*axis]];
                        prefix.push(Stmt::Assign{name:l.clone(),value:lower});
                        prefix.push(Stmt::Assign{name:e.clone(),value:Expr::Call("max".into(),vec![extent,Expr::IntLit("0".into())])});
                        prefix.push(Stmt::Assign{name:st.clone(),value:stride.clone()});
                        stride=bin(BinOp::Mul,id(st),id(e));
                    }
                    let size=Expr::Call("size".into(),vec![Expr::Ident(actual.clone())]);
                    prefix.push(Stmt::If{cond:bin(BinOp::Gt,stride,size),then_body:vec![Stmt::CallSub{name:"@error_stop".into(),
                        args:vec![Expr::Str(format!("explicit-shape dummy `{p}` of `{name}` is larger than its actual argument"))]}],else_body:None});
                }
                for (p,_,_,dims,actual) in &pointer_views {
                    // The extents must match: a POINTER actual is not associated
                    // by element sequence with a dummy of another shape.
                    for (axis,d) in dims.iter().enumerate() {
                        let mut extent=explicit_bounds(d).1;
                        crate::subroutines::expr(&mut extent,&names);
                        let size=Expr::Call("size".into(),vec![Expr::Ident(actual.clone()),Expr::IntLit((axis+1).to_string())]);
                        let extent=Expr::Call("max".into(),vec![extent,Expr::IntLit("0".into())]);
                        prefix.push(Stmt::If{cond:Expr::Bin(BinOp::Ne,Box::new(extent),Box::new(size)),then_body:vec![Stmt::CallSub{name:"@error_stop".into(),
                            args:vec![Expr::Str(format!("explicit-shape dummy `{p}` of `{}` requires its POINTER actual argument to have the same shape",name.rsplit('$').next().unwrap_or(name)))]}],else_body:None});
                    }
                }
                prefix.extend(undefine);
                let mut cloned = r.body.clone();
                cloned.splice(0..0,dummy_shape_setup);
                let mut dummy_lower_setup: HashMap<String,Vec<Stmt>> = HashMap::new();
                for p in &r.params {
                    if let Some((_,values))=local.get(&format!("@character_spec_length:{p}")) {
                        if let Some(Expr::Ident(length))=values.first() {cloned.push(Stmt::DummyIntent{name:p.clone(),intent:format!("@character_spec_length:{length}")});}
                    }
                    if intents.get(p).is_some_and(|i|i=="intent(in)") && local.get(p).is_some_and(|(_,d)|!d.is_empty()) {
                        cloned.push(Stmt::DummyIntent{name:p.clone(),intent:"@heap_readonly".into()});
                    }
                    if local.contains_key(&format!("@heap:{p}")) {
                        let field=|e:Expr|->Result<String>{if let Expr::Ident(n)=e{Ok(n)}else{bail!("ALLOCATABLE association requires writable descriptor fields")}};
                        let length=field(crate::allocatables::length(p,&local).context("missing dummy length")?)?;
                        let flag=field(crate::allocatables::allocated(p,&local).context("missing dummy status")?)?;
                        let axes=crate::allocatables::axes(p,&local).context("missing dummy axes")?;
                        let lower=crate::allocatables::lowers(p,&local).context("missing dummy lower bounds")?;
                        let count=axes.len();let axes=axes.into_iter().map(field).collect::<Result<Vec<_>>>()?;let lower=lower.into_iter().map(field).collect::<Result<Vec<_>>>()?;
                        if intents.get(p).is_some_and(|i|i=="intent(in)"){cloned.push(Stmt::DummyIntent{name:p.clone(),intent:"@heap_readonly".into()});}
                        cloned.extend([
                            Stmt::DummyIntent{name:p.clone(),intent:"@heap".into()},
                            Stmt::DummyIntent{name:p.clone(),intent:format!("@bounded:{length}:{flag}")},
                            Stmt::DummyIntent{name:p.clone(),intent:format!("@bounded_shape:{}",axes.join(":"))},
                            Stmt::DummyIntent{name:p.clone(),intent:format!("@bounded_lower:{}",lower.join(":"))},
                            Stmt::DummyIntent{name:p.clone(),intent:format!("@bounded_limits:{}",vec!["0";count].join(":"))},
                        ]);
                    }else if let Some(axes)=crate::allocatables::axes(p,&local) {
                        let axes=axes.iter().map(|e|if let Expr::Ident(n)=e {Ok(n.clone())}else{bail!("runtime dummy axes require descriptor fields")}).collect::<Result<Vec<_>>>()?;
                        cloned.push(Stmt::DummyIntent{name:p.clone(),intent:format!("@bounded_shape:{}",axes.join(":"))});
                        let mut lowers=vec![];
                        let mut setup=vec![];
                        for (axis,_) in axes.iter().enumerate() {
                            *serial+=1;let n=format!("@dummy_lower_{serial}");
                            let value=dummy_lowers.get(p).map(|v|v[axis].clone())
                                .unwrap_or_else(||Expr::IntLit("1".into()));
                            // A constant bound is written as a literal, so that
                            // element offsets need no arithmetic for a bound of 1.
                            if let Ok(constant)=crate::parameters::integer_constant(&value) {lowers.push(constant.to_string());continue;}
                            setup.push(Stmt::VarDecl{kind:TypeSpec::Integer(Some(8)),names:vec![n.clone()]});
                            setup.push(Stmt::Assign{name:n.clone(),value});
                            lowers.push(n);
                        }
                        dummy_lower_setup.insert(p.clone(),setup);
                        local.insert(format!("@lowers:{p}"),(TypeSpec::Integer(Some(8)),lowers.iter().map(|n|crate::allocatables::bound_token(n)).collect()));
                        cloned.push(Stmt::DummyIntent{name:p.clone(),intent:format!("@bounded_lower:{}",lowers.join(":"))});
                        if matches!(local.get(p),Some((TypeSpec::Integer(_)|TypeSpec::Real|TypeSpec::DoublePrecision|TypeSpec::Logical,_))) {
                        if let (Some(Expr::Ident(length)),Some(actual))=(crate::allocatables::length(p,&local),names.get(p)) {
                            if let Some(Expr::Ident(flag))=crate::allocatables::allocated(actual,&shapes) {
                                let borrowed=crate::heap::BORROWED_FIELD;
                                cloned.push(Stmt::DummyIntent{name:p.clone(),intent:format!("@bounded:{borrowed}{length}:{borrowed}{flag}")});
                            }
                        }
                        }
                    }

                    if local.contains_key(&format!("@target:{p}")) && intents.get(p).is_some_and(|i|i=="intent(in)") {
                        cloned.push(Stmt::DummyIntent{name:p.clone(),intent:"@pointer_readonly_target".into()});
                    }
                }
                cloned.retain(|s|!matches!(s,Stmt::DummyIntent{name,intent} if intent=="target" && r.params.contains(name)));
                for declaration in &mut cloned {
                    if let Stmt::VarDecl {names,..} = declaration { names.retain(|n| !r.params.contains(n) && !borrowed_widths.contains(n)); }
                }
                // Specification expressions follow declaration order, which
                // need not match the dummy argument list. Capture each lower
                // bound at its declaration, after all actuals are associated.
                let mut declarations=vec![];
                for statement in std::mem::take(&mut cloned) {
                    if let Stmt::ArrayDecl{name,..}=&statement {
                        if r.params.contains(name) {
                            declarations.extend(dummy_lower_setup.remove(name).unwrap_or_default());
                            continue;
                        }
                    }
                    if !matches!(&statement,Stmt::VarDecl{names,..} if names.is_empty()) {declarations.push(statement);}
                }
                cloned=declarations;
                // Preserve dependent local lengths before constant-length
                // specialization folds LEN to the physical storage width.
                let lengths: HashMap<_,_> = r.params.iter().filter_map(|p|
                    local.get(&format!("@character_spec_length:{p}"))
                        .and_then(|(_,v)|v.first()).map(|v|(p.clone(),v.clone()))).collect();
                let types = local.iter().map(|(n,(k,_))|(n.clone(),k.clone())).collect();
                let mut entry = vec![];
                for stmt in &mut cloned {
                    let (kind, names) = match stmt {
                        Stmt::VarDecl {kind,names} => (kind,names.clone()),
                        Stmt::ArrayDecl {kind,name,..} => (kind,vec![name.clone()]),
                        _ => continue,
                    };
                    if let TypeSpec::CharacterLength(expr) = kind {
                        let mut dynamic = expr.as_ref().clone();
                        crate::character_spec::dynamic_lengths(&mut dynamic, &lengths);
                        if &dynamic != expr.as_ref() {
                            let (value,capacity) = crate::character_spec::bounded(&dynamic,&types,&HashMap::new())?;
                            *serial += 1;
                            let length = format!("@actual_local_length_{serial}");
                            entry.push(Stmt::VarDecl {kind:TypeSpec::Integer(Some(8)),names:vec![length.clone()]});
                            entry.push(Stmt::Assign {name:length.clone(),value});
                            *kind = TypeSpec::Character(Some(capacity));
                            for name in names {
                                entry.push(Stmt::DummyIntent {name,intent:format!("@character_spec_length:{length}")});
                            }
                        }
                    }
                }
                cloned.splice(0..0,entry);
                let stable = stable(&cloned);
                specialize(
                    &mut cloned,
                    &mut local,
                    &absent,
                    &mut HashMap::new(),
                    &stable,
                )?;
                crate::subroutines::rename(&mut cloned, &names, &r.params, serial)?;
                bind_scalar_views(&mut cloned,&scalar_views)?;
                bind_sequence_views(&mut cloned,&sequence_views)?;
                for (_,view,kind,dims,actual) in &pointer_views {
                    let first=cloned.iter().position(|s|!matches!(s,Stmt::SourceLocation(_)|Stmt::VarDecl{..}|Stmt::ArrayDecl{..}|Stmt::InitializedDecl{..}
                        |Stmt::DummyIntent{..}|Stmt::Implicit(_)|Stmt::Use{..}|Stmt::DerivedDecl{..}|Stmt::DerivedType{..})).unwrap_or(cloned.len());
                    let lowers:Vec<Expr>=dims.iter().map(|d|{let mut l=explicit_bounds(d).0;crate::subroutines::expr(&mut l,&names);l}).collect();
                    let mut args=vec![Expr::Ident(view.clone()),Expr::Ident(actual.clone())];
                    if lowers.iter().any(|l|crate::parameters::integer_constant(l).ok()!=Some(1)) {
                        args.push(Expr::Call("@pointer_remap".into(),lowers.into_iter().map(|l|Expr::Section{name:String::new(),lower:Some(Box::new(l)),upper:None,stride:None}).collect()));
                    }
                    cloned.splice(first..first,[
                        Stmt::ArrayDecl{kind:kind.clone(),name:view.clone(),dims:vec![Expr::Ident("@deferred_extent".into());dims.len()]},
                        Stmt::DummyIntent{name:view.clone(),intent:"pointer".into()},
                        Stmt::CallSub{name:"@pointer_associate".into(),args},
                    ]);
                }
                // After renaming, which gives the dummy's uses the view's name.
                for (p,view,kind,dims,_,fields) in &explicit_views {
                    let first=cloned.iter().position(|s|!matches!(s,Stmt::SourceLocation(_)|Stmt::VarDecl{..}|Stmt::ArrayDecl{..}|Stmt::InitializedDecl{..}
                        |Stmt::DummyIntent{..}|Stmt::Implicit(_)|Stmt::Use{..}|Stmt::DerivedDecl{..}|Stmt::DerivedType{..})).unwrap_or(cloned.len());
                    let mut declared=vec![
                        Stmt::ArrayDecl{kind:kind.clone(),name:view.clone(),dims:vec![Expr::Ident("@deferred_extent".into());dims.len()]},
                        Stmt::DummyIntent{name:view.clone(),intent:"pointer".into()},
                        Stmt::DummyIntent{name:view.clone(),intent:format!("@borrowed_descriptor:{}",fields.join(","))},
                    ];
                    let out=intents.get(p).is_some_and(|i|i=="intent(out)");
                    cloned.splice(first..first,std::mem::take(&mut declared));
                    if out {
                        let first=first+3;
                        cloned.insert(first,Stmt::CallSub{name:"@borrowed_out".into(),args:vec![Expr::Ident(view.clone())]});
                    }
                }
                fn bind_c_views(body:&mut Vec<Stmt>,views:&HashMap<String,Expr>) {
                    for s in body {
                        if let Stmt::CallSub{name,args}=s {
                            if name=="@c_desc_bind" {if let Some(Expr::Ident(n))=args.last() {if let Some(view)=views.get(n) {*args.last_mut().unwrap()=view.clone();}}}
                        }
                        for child in crate::procedure_arguments::children(s) {bind_c_views(child,views);}
                    }
                }
                bind_c_views(&mut cloned,&c_views);
                let mut call_shapes = shapes.clone();
                for statement in &prefix {
                    if let Stmt::VarDecl { kind, names } = statement {
                        for name in names { call_shapes.insert(name.clone(), (kind.clone(), vec![])); }
                    }
                }
                active.push(name.clone());
                expand(&mut cloned, &call_shapes, routines, procedures, functions, function_lower, active, serial)?;
                active.pop();
                crate::subroutines::inline_returns(&mut cloned,serial)?;
                // Dummy bounds belong to the callee scope. In particular they
                // must not rebase array temporaries while their actual values
                // are still being materialized in the association prefix.
                prefix.push(Stmt::Block { body: cloned });
                prefix.extend(copy_back);
                *s = Stmt::Block { body: prefix };
                continue;
            }
        }
        match s {
            Stmt::Module { .. }
            | Stmt::Function { .. }
            | Stmt::Subroutine { .. }
            | Stmt::Block { .. }
            | Stmt::Do { .. }
            | Stmt::DoWhile { .. }
            | Stmt::If { .. }
            | Stmt::SelectCase { .. } => {
                for b in crate::procedure_arguments::children(s) {
                    if !already_expanded(b, active) {
                        expand(b, &shapes, routines, procedures, functions, function_lower, active, serial)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
    })();
    result.map_err(|e| crate::source_diagnostics::at(e, statement_location.get()))
}
/// Fold `.and.` and `.or.` with a constant operand, as `debug .and. x < 0`
/// with `debug` a `.false.` PARAMETER, so that specialization drops a branch
/// that cannot run. The standard lets the other operand go unevaluated.
fn fold_logical(e: &mut Expr) {
    match e {
        Expr::Un(crate::ast::UnOp::Not, a) => {
            fold_logical(a);
            if let Expr::Logical(v) = **a { *e = Expr::Logical(!v); }
        }
        Expr::Bin(op @ (BinOp::And | BinOp::Or), a, b) => {
            fold_logical(a);
            fold_logical(b);
            let and = matches!(op, BinOp::And);
            let folded = match (&**a, &**b) {
                (Expr::Logical(v), _) | (_, Expr::Logical(v)) if *v != and => Some(Expr::Logical(*v)),
                (Expr::Logical(_), other) | (other, Expr::Logical(_)) => Some(other.clone()),
                _ => None,
            };
            if let Some(f) = folded { *e = f; }
        }
        _ => {}
    }
}

pub fn resolve(mut p: Program) -> Result<Program> {
    p = crate::compile_profile::run("crate::allocatables::hoist_pack_subscripts", || crate::allocatables::hoist_pack_subscripts(p))?;
    p = crate::compile_profile::run("crate::allocatables::hoist_array_results", || crate::allocatables::hoist_array_results(p))?;
    p = crate::compile_profile::run("crate::input_items::prepare", || crate::input_items::prepare(p))?;
    p = crate::compile_profile::run("crate::modules::capture", || crate::modules::capture(p))?;
    p = crate::compile_profile::run("crate::recursive_array_results::resolve", || crate::recursive_array_results::resolve(p))?;
    p = crate::compile_profile::run("crate::heap::automatic_locals", || crate::heap::automatic_locals(p))?;
    p = crate::compile_profile::run("crate::heap::prepare", || crate::heap::prepare(p))?;
    p = crate::compile_profile::run("crate::modules::prepare_globals", || crate::modules::prepare_globals(p))?;
    p = crate::compile_profile::run("crate::internal_procedures::resolve", || crate::internal_procedures::resolve(p))?;
    p = crate::compile_profile::run("crate::optional::resolve", || crate::optional::resolve(p))?;
    p = crate::compile_profile::run("crate::recursive_arrays::resolve", || crate::recursive_arrays::resolve(p))?;
    p = crate::compile_profile::run("crate::output::prepare_formatted", || crate::output::prepare_formatted(p))?;
    let (prepared,mut function_lower)=crate::compile_profile::run("character_elementals::prepare", || crate::character_elementals::prepare(p))?;
    p=prepared;
    p = crate::compile_profile::run("crate::output::prepare_formatted", || crate::output::prepare_formatted(p))?;
    p = crate::compile_profile::run("crate::constructor_expressions::resolve", || crate::constructor_expressions::resolve(p))?;
    p = crate::compile_profile::run("crate::pointers::prepare", || crate::pointers::prepare(p))?;
    p = crate::compile_profile::run("crate::constructors::prepare_arguments", || crate::constructors::prepare_arguments(p))?;
    p = crate::compile_profile::run("crate::allocatables::prepare", || crate::allocatables::prepare(p))?;
    p = crate::compile_profile::run("crate::modules::bind_descriptors", || crate::modules::bind_descriptors(p))?;
    p = crate::compile_profile::run("crate::vector_subscripts::resolve", || crate::vector_subscripts::resolve(p))?;
    p = crate::compile_profile::run("crate::array_bounds::resolve", || crate::array_bounds::resolve(p))?;
    crate::elemental::validate_program(&p)?;
    fn collect(body: &mut Vec<Stmt>, routines: &mut HashMap<String, Routine>) {
        body.retain_mut(|s| match s {
            Stmt::Subroutine {
                name, params, body, elemental, ..
            } if *elemental || name.starts_with("@array_function$") || body.iter().any(|s|matches!(s,Stmt::DummyIntent{name,intent} if intent=="pointer" && params.contains(name))) || body
                .iter()
                .any(|s| matches!(s,Stmt::ArrayDecl{name,..} if params.contains(name))
                    || matches!(s,Stmt::VarDecl {kind:TypeSpec::Character(_) | TypeSpec::CharacterAssumed,names} if names.iter().any(|n| params.contains(n)))) =>
            {
                routines.insert(
                    name.clone(),
                    Routine {
                        elemental: *elemental,
                        params: params.clone(),
                        body: body.clone(),
                    },
                );
                false
            }
            Stmt::Module { body, .. } => {
                collect(body, routines);
                true
            }
            _ => true,
        });
    }
    let functions=crate::elemental::functions(&p);
    let mut routines = HashMap::new();
    collect(&mut p.body, &mut routines);
    let procedures=std::sync::Arc::new(routines.iter().map(|(n,r)| (n.clone(),r.params.iter().map(|p|crate::c_interop::association_intent(&r.body,p)).collect())).collect());
    let mut call_serial=0;
    EXPANDED.with(|e| e.borrow_mut().clear());
    crate::compile_profile::run("array_calls::expand", || expand(&mut p.body, &Shapes::new(), &routines, &procedures, &functions, &function_lower, &mut vec![], &mut call_serial))?;
    record_expanded(&mut p.body);
    // Expanding a descriptor-backed function can expose further function calls
    // in its helper body. Alternate the two passes until those calls are bound.
    for pass in 0..128 {
        p=crate::compile_profile::run("character_elementals::finish", || function_lower.finish(p))?;
        p = crate::compile_profile::run("crate::constructors::prepare_arguments", || crate::constructors::prepare_arguments(p))?;
        crate::compile_profile::run("array_calls::expand", || expand(&mut p.body, &Shapes::new(), &routines, &procedures, &functions, &function_lower, &mut vec![], &mut call_serial))?;
        record_expanded(&mut p.body);
        if !function_lower.contains_calls(&p.body) {break;}
        if pass==127 {bail!("array/function call specialization did not converge after 128 passes");}
    }
    EXPANDED.with(|e| e.borrow_mut().clear());
    // Writable assumed-length CHARACTER dummies have concrete storage only
    // after call-site specialization. Capture their internal output lists now.
    p = crate::compile_profile::run("crate::output::prepare_formatted", || crate::output::prepare_formatted(p))?;
    p = crate::compile_profile::run("crate::pointers::resolve", || crate::pointers::resolve(p))?;
    p = crate::compile_profile::run("crate::modules::bind_descriptors", || crate::modules::bind_descriptors(p))?;
    p = crate::compile_profile::run("crate::modules::finish_bounds", || crate::modules::finish_bounds(p))?;
    p = crate::compile_profile::run("crate::vector_subscripts::finish", || crate::vector_subscripts::finish(p))?;
    p = crate::compile_profile::run("crate::allocatables::finish", || crate::allocatables::finish(p))?;
    p = crate::compile_profile::run("crate::output::prepare_character_views", || crate::output::prepare_character_views(p))?;
    p = crate::compile_profile::run("crate::constructors::resolve", || crate::constructors::resolve(p))?;
    p = crate::compile_profile::run("crate::multidim::prepare_character_storage", || crate::multidim::prepare_character_storage(p))?;
    let p = crate::compile_profile::run("crate::heap_characters::resolve", || crate::heap_characters::resolve(p))?;
    let p = crate::compile_profile::run("crate::character_arrays::resolve", || crate::character_arrays::resolve(p))?;
    let p = crate::compile_profile::run("crate::substrings::resolve", || crate::substrings::resolve(p))?;
    let p = crate::compile_profile::run("crate::function_arrays::resolve", || crate::function_arrays::resolve(p))?;
    crate::compile_profile::run("crate::multidim::resolve", || crate::multidim::resolve(p))
}

#[cfg(test)]
mod tests {
    fn lower(source: &str) -> anyhow::Result<crate::ast::Program> {
        let tokens = crate::lexer::lex(source);
        let p = crate::parser::parse_with_src(source, &tokens, "array_calls.f90").unwrap();
        crate::reductions::resolve(super::resolve(crate::parameters::resolve(p)?)?)
    }
    #[test]
    fn scalar_function_in_select_case_preserves_result_storage() {
        let p=lower(include_str!("../tests/programs/xacv_median_select_case.f90")).unwrap();
        crate::initialized::instrument(p).unwrap();
    }
    #[test]
    fn rejects_unsupported_or_invalid_array_calls() {
        for (actual,decl,dummy,body,error) in [
            ("a","real(8) :: a(2)","real(8),intent(out)::b(:),c(:)","b=0.0d0","missing required"),
            ("a","integer :: a(2)","real(8),intent(out)::b(:)","b=0.0d0","type or rank"),
            ("a","real(8) :: a(2)","real(8),intent(in)::b(:)","b=0.0d0","INTENT(IN)"),
            ("a","real(8),parameter::a(2)=[1.0d0,2.0d0]","real(8),intent(out)::b(:)","b=0.0d0","PARAMETER"),
            ("a","real(8) :: a(2)","real(8),intent(out)::b(:)","real(8)::scratch(:)\nallocate(scratch(2))\nb=0.0d0","ALLOCATABLE"),
            ("a","real(8) :: a(2)","real(8),intent(out)::b(:)","real(8),allocatable::scratch(:)\nallocate(scratch(2))\nallocate(scratch(2))\nb=0.0d0","repeated ALLOCATE"),
        ] {
            let params=if dummy.contains(",c(:)") {"b,c"} else {"b"};
            let source=format!("program main\n{decl}\ncall f({actual})\ncontains\nsubroutine f({params})\n{dummy}\n{body}\nend subroutine f\nend program main");
            let err=lower(&source).unwrap_err();assert!(format!("{err:#}").contains(error),"{err:#}");
        }
    }
    #[test]
    fn mixture_and_array_features_lower_and_check_initialization() {
        for source in [
            include_str!("../tests/47_normal_mixture.f90"),
            include_str!("../tests/48_array_calls_expressions.f90"),
        ] {
            let p = lower(source).unwrap();
            crate::initialized::instrument(p).unwrap();
        }
    }
}
