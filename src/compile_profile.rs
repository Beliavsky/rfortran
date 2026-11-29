// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Beliavsky
// See LICENSE-MIT in the repository root.

//! Opt-in compiler pass timings on stderr: RFORT_TIME_PASSES=1.
use std::{sync::OnceLock, time::Instant};

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("RFORT_TIME_PASSES").is_some_and(|v| v == "1"))
}

pub(crate) struct Pass<'a> {
    name: &'a str,
    start: Option<Instant>,
}

impl<'a> Pass<'a> {
    pub(crate) fn new(name: &'a str) -> Self {
        let start = enabled().then(|| {
            eprintln!("[pass] start {name}");
            Instant::now()
        });
        Self { name, start }
    }
}

impl Drop for Pass<'_> {
    fn drop(&mut self) {
        if let Some(start) = self.start {
            eprintln!("[pass] end {}: {:.3}s", self.name, start.elapsed().as_secs_f64());
        }
    }
}

pub(crate) fn run<T>(name: &str, f: impl FnOnce() -> T) -> T {
    let _pass = Pass::new(name);
    f()
}

pub(crate) struct Work {
    name: &'static str,
    start: Option<Instant>,
}

impl Work {
    pub(crate) fn new(name: &'static str) -> Self {
        Self { name, start: enabled().then(Instant::now) }
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let Some(start) = self.start else { return };
        struct Totals {
            last: Instant,
            values: std::collections::BTreeMap<&'static str, (u64, f64, f64)>,
        }
        thread_local! {
            static TOTALS: std::cell::RefCell<Totals> = std::cell::RefCell::new(Totals {
                last: Instant::now(), values: Default::default(),
            });
        }
        TOTALS.with(|totals| {
            let mut totals = totals.borrow_mut();
            let seconds = start.elapsed().as_secs_f64();
            let entry = totals.values.entry(self.name).or_default();
            entry.0 += 1;
            entry.1 += seconds;
            entry.2 = entry.2.max(seconds);
            if totals.last.elapsed().as_secs() >= 2 {
                for (name, (calls, total, max)) in &totals.values {
                    eprintln!("[work] {name}: calls={calls} total={total:.3}s max={max:.3}s");
                }
                totals.last = Instant::now();
            }
        });
    }
}

fn statements(body: &[crate::ast::Stmt]) -> usize {
    use crate::ast::Stmt;
    body.iter().map(|s| 1 + match s {
        Stmt::Function { body, .. } | Stmt::Subroutine { body, .. } | Stmt::Module { body, .. }
        | Stmt::Block { body } | Stmt::Do { body, .. } | Stmt::DoWhile { body, .. } => statements(body),
        Stmt::If { then_body, else_body, .. } => statements(then_body) + else_body.as_deref().map_or(0, statements),
        Stmt::SelectCase { cases, default, .. } => {
            cases.iter().map(|c| statements(&c.body)).sum::<usize>() + default.as_deref().map_or(0, statements)
        }
        _ => 0,
    }).sum()
}

/// With RFORT_TIME_PASSES=1, the statement counts of the main program and of
/// the largest procedures, before lowering to IR.
pub(crate) fn report_program_sizes(program: &crate::ast::Program) {
    use crate::ast::Stmt;
    if !enabled() { return; }
    report_inlines();
    let mut sizes = vec![];
    fn walk(body: &[Stmt], prefix: &str, sizes: &mut Vec<(usize, String)>) {
        for s in body {
            match s {
                Stmt::Function { name, body, .. } | Stmt::Subroutine { name, body, .. } => {
                    sizes.push((statements(body), format!("{prefix}{name}")));
                    walk(body, &format!("{prefix}{name}/"), sizes);
                }
                Stmt::Module { name, body, .. } => walk(body, &format!("{prefix}{name}/"), sizes),
                _ => {}
            }
        }
    }
    walk(&program.body, "", &mut sizes);
    let main: usize = program.body.iter()
        .filter(|s| !matches!(s, Stmt::Function { .. } | Stmt::Subroutine { .. } | Stmt::Module { .. }))
        .map(|s| statements(std::slice::from_ref(s))).sum();
    let total: usize = sizes.iter().map(|s| s.0).sum::<usize>() + main;
    eprintln!("[size] statements: main program {main}, {} procedures, {total} in all", sizes.len());
    sizes.sort_by(|a, b| b.cmp(a));
    for (n, name) in sizes.iter().take(15) { eprintln!("[size]   {n:>9} {name}"); }
}

/// With RFORT_TIME_PASSES=1, the largest IR functions by top-level statements.
pub(crate) fn report_ir_sizes(module: &crate::ir::Module) {
    if !enabled() { return; }
    let mut sizes: Vec<(usize, &str)> = module.funcs.iter().map(|f| (f.body.len(), f.name.as_str())).collect();
    let total: usize = sizes.iter().map(|s| s.0).sum();
    eprintln!("[size] IR: {} functions, {total} top-level statements", sizes.len());
    sizes.sort_by(|a, b| b.cmp(a));
    for (n, name) in sizes.iter().take(15) { eprintln!("[size]   {n:>9} {name}"); }
}

thread_local! {
    static INLINES: std::cell::RefCell<std::collections::HashMap<String, (usize, usize)>> = Default::default();
}
/// TEMPORARY: counts call-site copies of each specialized subroutine.
pub(crate) fn count_inline(name: &str, body: &[crate::ast::Stmt]) {
    if !enabled() { return; }
    let n = statements(body);
    INLINES.with(|m| { let mut m = m.borrow_mut(); let e = m.entry(name.to_string()).or_default(); e.0 += 1; e.1 = n; });
}
pub(crate) fn report_inlines() {
    if !enabled() { return; }
    INLINES.with(|m| {
        let m = m.borrow();
        let mut v: Vec<_> = m.iter().map(|(k, (c, n))| (c * n, *c, *n, k.clone())).collect();
        v.sort_by(|a, b| b.cmp(a));
        eprintln!("[inline] {} routines, {} copies", v.len(), v.iter().map(|x| x.1).sum::<usize>());
        for (t, c, n, k) in v.iter().take(40) { eprintln!("[inline] {t:>9} = {c:>6} x {n:>5} {k}"); }
    });
}
