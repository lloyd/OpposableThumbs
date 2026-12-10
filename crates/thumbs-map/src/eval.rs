//! What an expression is, without running it: the strings it could be, with
//! holes where a value isn't known until a user does something, and the
//! objects, functions, classes and modules on the way there.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::ir::{Func, Key, Kind, Klass, Node, Program_, Sym};

/// How far one question may be followed, and how deep.
const FUEL: u32 = 6_000;
const DEPTH: u32 = 60;
/// Ways one value may turn out.
const WAYS: usize = 8;

/// A piece of a string.
#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Lit(String),
    /// Something unknown, and what the code calls it.
    Hole(Rc<str>),
    /// A function's parameter, and the properties taken of it.
    Param(Func, u32, Vec<Rc<str>>),
}

#[derive(Clone, Debug)]
pub enum Val {
    /// Not known, and what the code calls it.
    Unknown(Rc<str>),
    /// An argument nobody passed.
    Missing,
    Str(Rc<Vec<Part>>),
    Num(f64),
    Bool(bool),
    Param(Func, u32, Vec<Rc<str>>),
    Object(Node, Env),
    Array(Node, Env),
    List(Rc<Vec<Val>>),
    Function(Func, Env, Option<Rc<Val>>),
    Class(Klass, Env),
    /// An object of a class, made with these arguments when they're known.
    Instance(Klass, Env),
    Module(Rc<str>),
    File(u32),
    /// A bundler's way to load a module, in one.
    Require(Rc<str>),
    Global(Rc<str>),
    Any(Rc<Vec<Val>>),
}

pub type Env = Option<Rc<Frame>>;

/// One call being followed: what its function was given.
#[derive(Debug)]
pub struct Frame {
    pub func: Func,
    pub args: Vec<Val>,
    pub this: Option<Val>,
    pub up: Env,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Bundler {
    Webpack,
    Metro,
    Turbopack,
}

#[derive(Clone, Debug)]
pub struct Module {
    pub func: Func,
    pub bundler: Bundler,
    /// Metro's list of the modules it needs.
    pub deps: Option<Node>,
}

pub struct World {
    pub p: Program_,
    pub modules: HashMap<Rc<str>, Module>,
    module_of: HashMap<Func, Rc<str>>,
    exports: HashMap<Rc<str>, HashMap<Box<str>, Node>>,
    /// `name.key = value`, by the name.
    sym_fields: HashMap<(Sym, Box<str>), Vec<Node>>,
    /// `this.key = value`, by the class or function it's in.
    class_fields: HashMap<(Klass, Box<str>), Vec<Node>>,
    /// `F.prototype.key = value`.
    proto: HashMap<(Func, Box<str>), Node>,
    files: HashMap<String, u32>,
    /// The bundle each file is part of: two on one page reuse module ids.
    scope: Vec<u32>,
    /// `x.u = f`: how a bundler's runtime names its chunks, and on what.
    runtimes: Vec<(Node, Node)>,
    memo: RefCell<HashMap<Sym, Val>>,
    open: RefCell<HashSet<Sym>>,
    fuel: Cell<u32>,
    /// Set when an answer depended on a question still being asked.
    looped: Cell<bool>,
}

pub fn lit(s: &str) -> Val {
    Val::Str(Rc::new(vec![Part::Lit(s.into())]))
}

fn unknown(s: &str) -> Val {
    Val::Unknown(s.into())
}

impl Val {
    /// The text, when it's all known.
    pub fn text(&self) -> Option<String> {
        match self {
            Val::Str(p) => match p.as_slice() {
                [] => Some(String::new()),
                [Part::Lit(s)] => Some(s.clone()),
                _ => None,
            },
            Val::Num(n) => Some(format!("{n}")),
            _ => None,
        }
    }

    pub fn known(&self) -> bool {
        !matches!(self, Val::Unknown(_) | Val::Missing)
    }

    /// Every way it could be.
    pub fn ways(&self) -> Vec<Val> {
        match self {
            Val::Any(v) => v.to_vec(),
            v => vec![v.clone()],
        }
    }

    pub fn any(all: impl IntoIterator<Item = Val>) -> Val {
        let mut out: Vec<Val> = Vec::new();
        let mut un = None;
        for v in all.into_iter().flat_map(|v| v.ways()) {
            match v {
                Val::Missing => {}
                Val::Unknown(_) => {
                    un.get_or_insert(v);
                }
                v if out.len() < WAYS && !out.iter().any(|o| same(o, &v)) => out.push(v),
                _ => {}
            }
        }
        match out.len() {
            0 => un.unwrap_or(Val::Missing),
            1 => out.pop().unwrap(),
            _ => Val::Any(Rc::new(out)),
        }
    }
}

fn same(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Str(a), Val::Str(b)) => a == b,
        (Val::Num(a), Val::Num(b)) => a == b,
        (Val::Bool(a), Val::Bool(b)) => a == b,
        (Val::Object(a, _), Val::Object(b, _)) | (Val::Array(a, _), Val::Array(b, _)) => a == b,
        (Val::Function(a, ..), Val::Function(b, ..)) => a == b,
        (Val::Class(a, _), Val::Class(b, _)) => a == b,
        (Val::Instance(a, _), Val::Instance(b, _)) => a == b,
        (Val::Module(a), Val::Module(b)) => a == b,
        (Val::Global(a), Val::Global(b)) => a == b,
        (Val::Param(a, i, p), Val::Param(b, j, q)) => a == b && i == j && p == q,
        _ => false,
    }
}

impl World {
    pub fn new(p: Program_) -> World {
        let mut w = World {
            p,
            modules: HashMap::new(),
            module_of: HashMap::new(),
            exports: HashMap::new(),
            sym_fields: HashMap::new(),
            class_fields: HashMap::new(),
            proto: HashMap::new(),
            files: HashMap::new(),
            scope: Vec::new(),
            runtimes: Vec::new(),
            memo: RefCell::new(HashMap::new()),
            open: RefCell::new(HashSet::new()),
            fuel: Cell::new(FUEL),
            looped: Cell::new(false),
        };
        for (i, f) in w.p.files.iter().enumerate() {
            let base = f.url.split(['?', '#']).next().unwrap_or(&f.url);
            let name = base.rsplit('/').next().unwrap_or(base);
            w.files.entry(name.to_string()).or_insert(i as u32);
        }
        w.find_scopes();
        w.find_modules();
        w.find_stores();
        w
    }

    fn find_scopes(&mut self) {
        let mut names: HashMap<Box<str>, u32> = HashMap::new();
        let mut scope: Vec<Option<u32>> = vec![None; self.p.files.len()];
        for (n, k) in self.p.nodes.iter().enumerate() {
            if let Kind::Member(_, m) = k
                && (m.starts_with("webpackChunk")
                    || m.starts_with("webpackJsonp")
                    || m.starts_with("rspackChunk")
                    || m.starts_with("TURBOPACK"))
            {
                let next = names.len() as u32;
                let id = *names.entry(m.clone()).or_insert(next);
                scope[self.p.at[n].0 as usize].get_or_insert(id);
            }
        }
        // A file with no bundle to its name: Metro's are all one, and any
        // other table of modules is its own.
        let own = names.len() as u32 + 1;
        self.scope = scope.into_iter().map(|s| s.unwrap_or(own)).collect();
    }

    fn scoped(&self, key: &str, n: Node) -> Rc<str> {
        let file = self.p.at[n as usize].0 as usize;
        format!("{}/{key}", self.scope.get(file).copied().unwrap_or(0)).into()
    }

    fn module(&mut self, key: &str, node: Node, bundler: Bundler, deps: Option<Node>) {
        // `(0, eval)`-style wrappers aside, a module is a function.
        if let Kind::Function(func) = self.p.nodes[node as usize] {
            let key = self.scoped(key, node);
            if !self.modules.contains_key(&key) {
                self.module_of.insert(func, key.clone());
                self.modules.insert(
                    key,
                    Module {
                        func,
                        bundler,
                        deps,
                    },
                );
            }
        }
    }

    fn key_of(&self, n: Node) -> Option<String> {
        match self.p.kind(n) {
            Kind::Num(x) => Some(format!("{x}")),
            Kind::Str(s) => Some(s.to_string()),
            _ => None,
        }
    }

    fn find_modules(&mut self) {
        // Webpack's table: an object of nothing but functions, by id or path.
        for i in 0..self.p.objects.len() {
            let n = self.p.objects[i].0;
            let Kind::Object(props) = self.p.kind(n) else {
                continue;
            };
            let id = |k: &str| {
                !k.is_empty() && (k.bytes().all(|b| b.is_ascii_digit()) || k.contains('/'))
            };
            let all = props.iter().all(|p| {
                matches!(&p.key, Key::Name(k) if id(k))
                    && matches!(self.p.kind(p.value), Kind::Function(_))
            });
            if props.is_empty() || !all {
                continue;
            }
            self.table(n);
        }
        for i in 0..self.p.calls.len() {
            let n = self.p.calls[i].0;
            let Kind::Call(callee, args) = self.p.kind(n).clone() else {
                continue;
            };
            match self.p.kind(callee).clone() {
                Kind::Global(g) if &*g == "__d" && args.len() >= 2 => {
                    if let Some(k) = self.key_of(args[1]) {
                        self.module(&k, args[0], Bundler::Metro, args.get(2).copied());
                    }
                }
                Kind::Member(_, m) if &*m == "push" && args.len() == 1 => {
                    let Kind::Array(items) = self.p.kind(args[0]).clone() else {
                        continue;
                    };
                    if items.len() >= 2
                        && matches!(self.p.kind(items[0]), Kind::Array(_))
                        && matches!(self.p.kind(items[1]), Kind::Object(_))
                    {
                        self.table(items[1]);
                        continue;
                    }
                    for pair in items.windows(2) {
                        if let (Some(k), Kind::Function(_)) =
                            (self.key_of(pair[0]), self.p.kind(pair[1]))
                        {
                            self.module(&k, pair[1], Bundler::Turbopack, None);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn table(&mut self, n: Node) {
        let Kind::Object(props) = self.p.kind(n).clone() else {
            return;
        };
        for p in props.iter() {
            if let Key::Name(k) = &p.key {
                self.module(k, p.value, Bundler::Webpack, None);
            }
        }
    }

    /// The module parameter a name is, when it is one: the module, and which.
    fn module_param(&self, n: Node) -> Option<(Rc<str>, u32)> {
        let Kind::Id(s) = self.p.kind(n) else {
            return None;
        };
        self.p.syms[*s as usize]
            .iter()
            .find_map(|d| match self.p.kind(*d) {
                Kind::Param(f, i) => self.module_of.get(f).map(|m| (m.clone(), *i)),
                _ => None,
            })
    }

    /// What a getter `() => x` gives.
    fn getter(&self, n: Node) -> Node {
        match self.p.kind(n) {
            Kind::Function(f) => self.p.funcs[*f as usize]
                .returns
                .first()
                .copied()
                .unwrap_or(n),
            _ => n,
        }
    }

    fn export(&mut self, m: &Rc<str>, name: &str, node: Node) {
        self.exports
            .entry(m.clone())
            .or_default()
            .entry(name.into())
            .or_insert(node);
    }

    fn find_stores(&mut self) {
        for i in 0..self.p.calls.len() {
            let n = self.p.calls[i].0;
            let Kind::Call(callee, args) = self.p.kind(n).clone() else {
                continue;
            };
            let Kind::Member(o, m) = self.p.kind(callee).clone() else {
                continue;
            };
            match &*m {
                // webpack: n.d(t, {name: () => x}), or n.d(t, "name", () => x)
                "d" if args.len() >= 2 => {
                    let Some((m, _)) = self.module_param(o) else {
                        continue;
                    };
                    match self.p.kind(args[1]).clone() {
                        Kind::Object(props) => {
                            for p in props.iter() {
                                if let Key::Name(k) = &p.key {
                                    let v = self.getter(p.value);
                                    self.export(&m, k, v);
                                }
                            }
                        }
                        Kind::Str(k) if args.len() > 2 => {
                            let v = self.getter(args[2]);
                            self.export(&m, &k, v);
                        }
                        _ => {}
                    }
                }
                // Turbopack: e.s(["name", () => x, "other", 0, y])
                "s" if !args.is_empty() => {
                    let Some((m, _)) = self.module_param(o) else {
                        continue;
                    };
                    if let Kind::Array(items) = self.p.kind(args[0]).clone() {
                        let mut j = 0;
                        while j + 1 < items.len() {
                            let Some(k) = self.key_of(items[j]) else {
                                break;
                            };
                            let mut v = items[j + 1];
                            j += 2;
                            if matches!(self.p.kind(v), Kind::Num(_)) && j < items.len() {
                                v = items[j];
                                j += 1;
                            } else {
                                v = self.getter(v);
                            }
                            self.export(&m, &k, v);
                        }
                    }
                }
                "defineProperty" if args.len() == 3 => {
                    let (Some((m, _)), Some(k)) =
                        (self.module_param(args[0]), self.key_of(args[1]))
                    else {
                        continue;
                    };
                    if let Kind::Object(props) = self.p.kind(args[2]).clone() {
                        for p in props.iter() {
                            if let Key::Name(g) = &p.key {
                                if &**g == "get" {
                                    let v = self.getter(p.value);
                                    self.export(&m, &k, v);
                                } else if &**g == "value" && k != "__esModule" {
                                    self.export(&m, &k, p.value);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        for s in std::mem::take(&mut self.p.stores) {
            if &*s.key == "u" {
                self.runtimes.push((s.target, s.value));
            }
            match self.p.kind(s.target).clone() {
                Kind::This => {
                    if let Some(c) = s.func.and_then(|f| self.p.funcs[f as usize].class) {
                        self.class_fields
                            .entry((c, s.key))
                            .or_default()
                            .push(s.value);
                    }
                }
                Kind::Id(sym) => {
                    if let Some((m, i)) = self.module_param(s.target) {
                        let b = self.modules[&m].bundler;
                        let at = |web, metro| if b == Bundler::Metro { metro } else { web };
                        if i == at(1, 5) || (b == Bundler::Turbopack && i == 2) {
                            self.export(&m, &s.key, s.value);
                        } else if i == at(0, 4) && &*s.key == "exports" {
                            self.export(&m, "*", s.value);
                        }
                        continue;
                    }
                    self.sym_fields
                        .entry((sym, s.key))
                        .or_default()
                        .push(s.value);
                }
                Kind::Member(o, k) if &*k == "prototype" => {
                    if let Kind::Id(sym) = self.p.kind(o)
                        && let Some(Kind::Function(f)) = self.p.syms[*sym as usize]
                            .first()
                            .map(|n| self.p.kind(*n).clone())
                    {
                        self.proto.insert((f, s.key), s.value);
                    }
                }
                Kind::Member(o, k) if &*k == "exports" => {
                    if let Some((m, _)) = self.module_param(o) {
                        self.export(&m, &s.key, s.value);
                    }
                }
                _ => {}
            }
        }
    }

    /// The chunks a bundler's runtime can load, and the path it puts in
    /// front of them when that's known.
    pub fn chunks(&self) -> Vec<(Option<String>, String)> {
        let mut out = Vec::new();
        for (target, f) in &self.runtimes {
            let Val::Function(func, ..) = self.ask(*f, &None) else {
                continue;
            };
            let from = self.p.funcs[func as usize].node;
            // Its ids are the keys of the tables the function looks in.
            let file = self.p.at[from as usize].0;
            let mut ids: Vec<String> = Vec::new();
            let end = self.p.funcs[func as usize].end;
            for n in from..end {
                if self.p.at[n as usize].0 != file {
                    break;
                }
                if let Kind::Object(props) = self.p.kind(n) {
                    for p in props.iter() {
                        if let Key::Name(k) = &p.key {
                            ids.push(k.to_string());
                        }
                    }
                }
            }
            ids.sort();
            ids.dedup();
            let base = match self.p.kind(*target) {
                Kind::Id(s) => self
                    .sym_fields
                    .get(&(*s, "p".into()))
                    .and_then(|v| v.iter().find_map(|n| self.ask(*n, &None).text())),
                _ => None,
            };
            for id in ids {
                self.fuel.set(FUEL);
                let arg = match id.parse::<f64>() {
                    Ok(n) => Val::Num(n),
                    Err(_) => lit(&id),
                };
                let v = self.apply(&Val::Function(func, None, None), vec![arg], None, 0);
                for v in v.ways() {
                    if let Some(t) = v.text()
                        && t.split('?').next().is_some_and(|t| t.ends_with("js"))
                    {
                        out.push((base.clone(), t));
                    }
                }
            }
        }
        out
    }

    /// The file an import names, by its file name: bundles never share one.
    pub fn file_named(&self, from: &str) -> Option<u32> {
        let base = from.split(['?', '#']).next().unwrap_or(from);
        self.files
            .get(base.rsplit('/').next().unwrap_or(base))
            .copied()
    }

    /// A new question, with all its fuel.
    pub fn refuel(&self) {
        self.fuel.set(FUEL);
    }

    /// `n`, asked fresh.
    pub fn ask(&self, n: Node, env: &Env) -> Val {
        self.fuel.set(FUEL);
        self.eval(n, env, 0)
    }

    fn spend(&self, depth: u32) -> bool {
        let f = self.fuel.get();
        if f == 0 || depth > DEPTH {
            self.looped.set(true);
            return false;
        }
        self.fuel.set(f - 1);
        true
    }

    pub fn eval(&self, n: Node, env: &Env, d: u32) -> Val {
        if !self.spend(d) {
            return unknown("");
        }
        let d = d + 1;
        match self.p.kind(n) {
            Kind::Str(s) => lit(s),
            Kind::Num(x) => Val::Num(*x),
            Kind::Bool(b) => Val::Bool(*b),
            Kind::Null => Val::Missing,
            Kind::Concat(parts) => {
                let vals: Vec<Val> = parts.iter().map(|p| self.eval(*p, env, d)).collect();
                self.concat(&vals)
            }
            Kind::Id(s) => self.symbol(*s, env, d),
            Kind::Global(g) if &**g == "undefined" => Val::Missing,
            Kind::Global(g) => Val::Global((&**g).into()),
            Kind::This => self.this(n, env),
            Kind::Super => unknown(""),
            Kind::Member(o, k) => {
                if let Kind::Id(s) = self.p.kind(*o)
                    && let Some(v) = self.sym_fields.get(&(*s, k.clone()))
                {
                    let mut all: Vec<Val> =
                        v.iter().take(4).map(|n| self.eval(*n, env, d)).collect();
                    let base = self.eval(*o, env, d);
                    all.push(self.get(&base, k, d));
                    return Val::any(all);
                }
                let o = self.eval(*o, env, d);
                self.get(&o, k, d)
            }
            Kind::Index(o, i) => {
                let o = self.eval(*o, env, d);
                let i = self.eval(*i, env, d);
                match i.text() {
                    Some(k) => self.get(&o, &k, d),
                    None => match &o {
                        // Any one of them, since which isn't known.
                        Val::Object(..) | Val::Array(..) => Val::any(self.each(&o, d)),
                        _ => unknown(""),
                    },
                }
            }
            Kind::Call(c, args) => self.call(*c, args, env, d),
            Kind::New(c, args) => {
                let name = match self.p.kind(*c) {
                    Kind::Global(g) => g.to_string(),
                    _ => String::new(),
                };
                if name == "URL" && !args.is_empty() {
                    let a = self.eval(args[0], env, d);
                    return match args.get(1) {
                        Some(b) => {
                            let b = self.eval(*b, env, d);
                            self.join(&a, &b)
                        }
                        None => a,
                    };
                }
                if name == "Request" && !args.is_empty() {
                    return self.eval(args[0], env, d);
                }
                match self.eval(*c, env, d) {
                    Val::Class(k, e) => {
                        let vals: Vec<Val> = args.iter().map(|a| self.eval(*a, env, d)).collect();
                        let e = match self.p.classes[k as usize].constructor {
                            Some(func) => Some(Rc::new(Frame {
                                func,
                                args: vals,
                                this: None,
                                up: e,
                            })),
                            None => e,
                        };
                        Val::Instance(k, e)
                    }
                    Val::Function(f, e, _) => Val::Function(f, e, None),
                    _ => unknown(""),
                }
            }
            Kind::Import(s) => match self
                .eval(*s, env, d)
                .text()
                .and_then(|t| self.file_named(&t))
            {
                Some(f) => Val::File(f),
                None => unknown(""),
            },
            Kind::Object(_) => Val::Object(n, env.clone()),
            Kind::Array(_) => Val::Array(n, env.clone()),
            Kind::Function(f) => Val::Function(*f, env.clone(), None),
            Kind::Class(c) => Val::Class(*c, env.clone()),
            Kind::Either(v) => {
                Val::any(v.iter().map(|n| self.eval(*n, env, d)).collect::<Vec<_>>())
            }
            Kind::Assign(_, v) => self.eval(*v, env, d),
            Kind::Spread(v) => self.eval(*v, env, d),
            Kind::Tagged(_, parts) => {
                let vals: Vec<Val> = parts.iter().map(|p| self.eval(*p, env, d)).collect();
                self.concat(&vals)
            }
            Kind::Param(f, i) => self.param(*f, *i, env),
            Kind::Rest(f, i) => {
                let mut e = env.as_ref();
                while let Some(fr) = e {
                    if fr.func == *f {
                        let from = (*i as usize).min(fr.args.len());
                        return Val::List(Rc::new(fr.args[from..].to_vec()));
                    }
                    e = fr.up.as_ref();
                }
                unknown("")
            }
            Kind::Imported(_, from, name) => match self.file_named(from) {
                Some(f) if &**name == "*" => Val::File(f),
                Some(f) => self.exported(f, name, d),
                None => Val::Global((&**name).into()),
            },
            Kind::Other => unknown(""),
        }
    }

    fn param(&self, f: Func, i: u32, env: &Env) -> Val {
        let mut e = env.as_ref();
        while let Some(fr) = e {
            if fr.func == f {
                let v = fr.args.get(i as usize).cloned().unwrap_or(Val::Missing);
                return self.passed(v, f, env, 0);
            }
            e = fr.up.as_ref();
        }
        if let Some(m) = self.module_of.get(&f) {
            let b = self.modules[m].bundler;
            let require = match b {
                Bundler::Webpack => i == 2,
                Bundler::Metro => (1..=3).contains(&i),
                Bundler::Turbopack => i == 0,
            };
            if require {
                return Val::Require(m.clone());
            }
            if b == Bundler::Metro
                && i == 6
                && let Some(d) = self.modules[m].deps
            {
                return Val::Array(d, None);
            }
        }
        Val::Param(f, i, Vec::new())
    }

    /// `v`, passed to `f`, where what it was made of came from a caller that's
    /// in `env` too: a wrapper's own wrapper.
    fn passed(&self, v: Val, f: Func, env: &Env, d: u32) -> Val {
        if d > 8 || !self.spend(d) {
            return v;
        }
        let find = |g: Func, i: u32| {
            let mut e = env.as_ref();
            while let Some(fr) = e {
                if fr.func == g && g != f {
                    return fr.args.get(i as usize).cloned();
                }
                e = fr.up.as_ref();
            }
            None
        };
        match v {
            Val::Param(g, i, path) => match find(g, i) {
                Some(mut w) => {
                    w = self.passed(w, g, env, d + 1);
                    for k in &path {
                        w = self.get(&w, k, d + 1);
                    }
                    w
                }
                None => Val::Param(g, i, path),
            },
            Val::Str(parts)
                if parts
                    .iter()
                    .any(|p| matches!(p, Part::Param(g, i, _) if find(*g, *i).is_some())) =>
            {
                let vals: Vec<Val> = parts
                    .iter()
                    .map(|p| match p {
                        Part::Param(g, i, path) => {
                            self.passed(Val::Param(*g, *i, path.clone()), f, env, d + 1)
                        }
                        p => Val::Str(Rc::new(vec![p.clone()])),
                    })
                    .collect();
                self.concat(&vals)
            }
            Val::Any(vs) => Val::any(
                vs.iter()
                    .map(|v| self.passed(v.clone(), f, env, d + 1))
                    .collect::<Vec<_>>(),
            ),
            Val::Object(n, None) => Val::Object(n, env.clone()),
            Val::Array(n, None) => Val::Array(n, env.clone()),
            v => v,
        }
    }

    fn symbol(&self, s: Sym, env: &Env, d: u32) -> Val {
        // With no call being followed, a name's value never changes.
        if env.is_none()
            && let Some(v) = self.memo.borrow().get(&s)
        {
            return v.clone();
        }
        if !self.open.borrow_mut().insert(s) {
            self.looped.set(true);
            return unknown(&self.p.sym_names[s as usize]);
        }
        let outer = self.looped.replace(false);
        let defs = &self.p.syms[s as usize];
        let v = Val::any(
            defs.iter()
                .take(6)
                .map(|n| self.eval(*n, env, d))
                .collect::<Vec<_>>(),
        );
        self.open.borrow_mut().remove(&s);
        let name = &self.p.sym_names[s as usize];
        let v = match v {
            Val::Unknown(h) if h.is_empty() => unknown(name),
            Val::Missing if defs.is_empty() => unknown(name),
            v => v,
        };
        let looped = self.looped.get();
        if env.is_none() && !looped {
            self.memo.borrow_mut().insert(s, v.clone());
        }
        self.looped
            .set(outer || looped && !self.open.borrow().is_empty());
        v
    }

    fn this(&self, n: Node, env: &Env) -> Val {
        let Some(f) = self.p.owner.get(&n) else {
            return unknown("");
        };
        let mut e = env.as_ref();
        while let Some(fr) = e {
            if fr.func == *f
                && let Some(t) = &fr.this
            {
                return t.clone();
            }
            e = fr.up.as_ref();
        }
        match self.p.funcs[*f as usize].class {
            Some(c) => Val::Instance(c, env.clone()),
            None => unknown("this"),
        }
    }

    fn exported(&self, f: u32, name: &str, d: u32) -> Val {
        if !self.spend(d) {
            return unknown("");
        }
        let file = &self.p.files[f as usize];
        if let Some(n) = file.exports.get(name) {
            return self.eval(*n, &None, d + 1);
        }
        for from in &file.all_from {
            if let Some(g) = self.file_named(from)
                && g != f
            {
                let v = self.exported(g, name, d + 1);
                if v.known() {
                    return v;
                }
            }
        }
        unknown(name)
    }

    pub fn get(&self, o: &Val, k: &str, d: u32) -> Val {
        if !self.spend(d) {
            return unknown(k);
        }
        let d = d + 1;
        match o {
            Val::Object(n, env) => {
                let Kind::Object(props) = self.p.kind(*n) else {
                    return unknown(k);
                };
                let mut spread = false;
                for p in props.iter().rev() {
                    match &p.key {
                        Key::Name(name) if &**name == k => {
                            if p.getter {
                                let v = self.eval(p.value, env, d);
                                return self.apply(&v, vec![], Some(o.clone()), d);
                            }
                            return match self.eval(p.value, env, d) {
                                Val::Function(f, e, None) => {
                                    Val::Function(f, e, Some(Rc::new(o.clone())))
                                }
                                v => v,
                            };
                        }
                        Key::Computed(c) => {
                            if self.eval(*c, env, d).text().as_deref() == Some(k) {
                                return self.eval(p.value, env, d);
                            }
                        }
                        Key::Spread => {
                            let v = self.eval(p.value, env, d);
                            match &v {
                                Val::Object(..) | Val::Param(..) | Val::Any(_) => {
                                    // Callers spread options over an address, not another
                                    // one: only an address they spell out wins.
                                    let named = matches!(k, "url" | "path")
                                        && props
                                            .iter()
                                            .any(|p| matches!(&p.key, Key::Name(n) if &**n == k));
                                    let got = self.get(&v, k, d);
                                    if got.known() && (!named || got.text().is_some()) {
                                        return got;
                                    }
                                }
                                _ => spread = true,
                            }
                        }
                        _ => {}
                    }
                }
                if spread { unknown(k) } else { Val::Missing }
            }
            Val::Array(n, env) => match (self.p.kind(*n), k.parse::<usize>()) {
                (Kind::Array(v), Ok(i)) => v.get(i).map_or(Val::Missing, |n| self.eval(*n, env, d)),
                _ => unknown(k),
            },
            Val::List(v) => match k.parse::<usize>() {
                Ok(i) => v.get(i).cloned().unwrap_or(Val::Missing),
                _ => unknown(k),
            },
            Val::Instance(c, env) => self.field(*c, k, o, env, d),
            Val::Class(c, env) => {
                for (name, n, getter) in &self.p.classes[*c as usize].members {
                    if &**name == k && !getter {
                        return self.eval(*n, env, d);
                    }
                }
                unknown(k)
            }
            Val::Module(m) => self.module_export(m, k, d),
            Val::File(f) => self.exported(*f, k, d),
            Val::Param(f, i, path) => {
                if path.len() > 4 {
                    return unknown(k);
                }
                let mut path = path.clone();
                path.push(k.into());
                Val::Param(*f, *i, path)
            }
            Val::Function(f, _, _) => match self.proto.get(&(*f, k.into())) {
                Some(n) => self.eval(*n, &None, d),
                None => unknown(k),
            },
            Val::Global(g) if g.len() < 60 => Val::Global(format!("{g}.{k}").into()),
            Val::Any(v) => Val::any(v.iter().map(|v| self.get(v, k, d)).collect::<Vec<_>>()),
            _ => unknown(k),
        }
    }

    fn field(&self, c: Klass, k: &str, this: &Val, env: &Env, d: u32) -> Val {
        if !self.spend(d) {
            return unknown(k);
        }
        let class = &self.p.classes[c as usize];
        for (name, n, getter) in &class.members {
            if &**name == k {
                let v = match self.eval(*n, env, d + 1) {
                    Val::Function(f, e, None) => Val::Function(f, e, Some(Rc::new(this.clone()))),
                    v => v,
                };
                if *getter {
                    return self.apply(&v, vec![], Some(this.clone()), d + 1);
                }
                return v;
            }
        }
        if let Some(v) = self.class_fields.get(&(c, k.into())) {
            return Val::any(
                v.iter()
                    .take(4)
                    .map(|n| self.eval(*n, env, d + 1))
                    .collect::<Vec<_>>(),
            );
        }
        if let Some(p) = class.parent
            && let Val::Class(p, _) = self.eval(p, env, d + 1)
            && p != c
        {
            return self.field(p, k, this, env, d + 1);
        }
        unknown(k)
    }

    fn module_export(&self, m: &Rc<str>, k: &str, d: u32) -> Val {
        if !self.spend(d) {
            return unknown(k);
        }
        let Some(ex) = self.exports.get(m) else {
            return unknown(k);
        };
        if let Some(n) = ex.get(k) {
            return self.eval(*n, &None, d + 1);
        }
        match ex.get("*") {
            Some(n) => {
                let v = self.eval(*n, &None, d + 1);
                if k == "default" {
                    v
                } else {
                    self.get(&v, k, d + 1)
                }
            }
            None => unknown(k),
        }
    }

    /// Every value in an object or array.
    pub fn each(&self, o: &Val, d: u32) -> Vec<Val> {
        match o {
            Val::Object(n, env) => match self.p.kind(*n) {
                Kind::Object(p) => p
                    .iter()
                    .take(WAYS)
                    .map(|p| self.eval(p.value, env, d + 1))
                    .collect(),
                _ => vec![],
            },
            Val::Array(n, env) => match self.p.kind(*n) {
                Kind::Array(v) => v
                    .iter()
                    .take(WAYS)
                    .map(|n| self.eval(*n, env, d + 1))
                    .collect(),
                _ => vec![],
            },
            Val::List(v) => v.to_vec(),
            _ => vec![],
        }
    }

    /// A Metro module's `deps[i]`, or an id, as the module it loads.
    fn load(&self, from: &Rc<str>, v: &Val) -> Val {
        let scope = from.split('/').next().unwrap_or("");
        match v.text() {
            Some(k) => Val::Module(format!("{scope}/{k}").into()),
            None => unknown(""),
        }
    }

    fn call(&self, c: Node, args: &[Node], env: &Env, d: u32) -> Val {
        // A method of a string or list, before asking what it belongs to.
        if let Kind::Member(o, m) = self.p.kind(c) {
            match &**m {
                "concat" | "replace" | "replaceAll" | "toString" | "trim" | "toLowerCase"
                | "toUpperCase" | "join" | "bind" | "then" | "freeze" | "assign" | "stringify"
                | "href" | "catch" | "filter" | "e" => {
                    let recv = self.eval(*o, env, d);
                    match (&**m, &recv) {
                        ("toUpperCase", _) if recv.text().is_some() => {
                            return lit(&recv.text().unwrap_or_default().to_uppercase());
                        }
                        ("toLowerCase", _) if recv.text().is_some() => {
                            return lit(&recv.text().unwrap_or_default().to_lowercase());
                        }
                        (
                            "replace" | "replaceAll" | "toString" | "trim" | "toUpperCase"
                            | "toLowerCase",
                            Val::Str(_) | Val::Param(..) | Val::Num(_) | Val::Any(_),
                        ) => return recv,
                        ("concat", Val::Str(_) | Val::Param(..)) => {
                            let mut v = vec![recv];
                            v.extend(args.iter().map(|a| self.eval(*a, env, d)));
                            return self.concat(&v);
                        }
                        ("concat", Val::Unknown(_))
                            if args.iter().any(
                                |a| matches!(self.p.kind(*a), Kind::Str(s) if s.contains('/')),
                            ) =>
                        {
                            let mut v = vec![recv];
                            v.extend(args.iter().map(|a| self.eval(*a, env, d)));
                            return self.concat(&v);
                        }
                        ("join" | "filter", Val::Array(..) | Val::List(_)) => {
                            if &**m == "filter" {
                                return recv;
                            }
                            let sep = args
                                .first()
                                .and_then(|a| self.eval(*a, env, d).text())
                                .unwrap_or(",".into());
                            let mut v = Vec::new();
                            for (i, x) in self.each(&recv, d).into_iter().enumerate() {
                                if i > 0 {
                                    v.push(lit(&sep));
                                }
                                v.push(x);
                            }
                            return self.concat(&v);
                        }
                        ("bind", Val::Function(f, e, _)) => {
                            let this = args.first().map(|a| Rc::new(self.eval(*a, env, d)));
                            return Val::Function(*f, e.clone(), this);
                        }
                        ("stringify", Val::Global(g)) if &**g == "JSON" => {
                            return args.first().map_or(unknown(""), |a| self.eval(*a, env, d));
                        }
                        ("freeze" | "assign", Val::Global(g)) if &**g == "Object" => {
                            return Val::any(
                                args.iter()
                                    .map(|a| self.eval(*a, env, d))
                                    .collect::<Vec<_>>(),
                            );
                        }
                        ("then", _) if matches!(recv, Val::Module(_) | Val::File(_)) => {
                            let f = args.first().map(|a| self.eval(*a, env, d));
                            return match f {
                                Some(f) => self.apply(&f, vec![recv], None, d),
                                None => recv,
                            };
                        }
                        _ => {}
                    }
                }
                // Webpack's n.n(x) wraps a module; Turbopack's e.i(id) loads one.
                "n" | "t" | "i" | "r" | "A" => {
                    if let Val::Require(m) = self.eval(*o, env, d)
                        && let Some(a) = args.first()
                    {
                        let v = self.eval(*a, env, d);
                        return match v {
                            Val::Module(_) => v,
                            v => self.load(&m, &v),
                        };
                    }
                }
                _ => {}
            }
        }
        let f = self.eval(c, env, d);
        match &f {
            Val::Require(m) => {
                return match args.first() {
                    Some(a) => {
                        let v = self.eval(*a, env, d);
                        self.load(m, &v)
                    }
                    None => unknown(""),
                };
            }
            // A module wrapped by n.n, called to unwrap it.
            Val::Module(m) => return self.module_export(m, "default", d),
            Val::Global(g)
                if matches!(
                    &**g,
                    "encodeURIComponent" | "encodeURI" | "String" | "decodeURIComponent" | "Object"
                ) =>
            {
                return args.first().map_or(unknown(""), |a| self.eval(*a, env, d));
            }
            _ => {}
        }
        if !matches!(f, Val::Function(..) | Val::Any(_)) {
            return unknown(&self.called(c));
        }
        let vals = self.arguments(args, env, d);
        let this = match &f {
            Val::Function(_, _, t) => t.as_deref().cloned(),
            _ => None,
        };
        match self.apply(&f, vals, this, d) {
            Val::Unknown(h) if h.is_empty() => unknown(&self.called(c)),
            v => v,
        }
    }

    /// What a callee is called.
    pub fn called(&self, c: Node) -> String {
        match self.p.kind(c) {
            Kind::Member(_, k) => k.to_string(),
            Kind::Global(g) => g.to_string(),
            Kind::Id(s) => self.p.sym_names[*s as usize].to_string(),
            _ => String::new(),
        }
    }

    pub fn arguments(&self, args: &[Node], env: &Env, d: u32) -> Vec<Val> {
        let mut out = Vec::new();
        for a in args {
            if let Kind::Spread(v) = self.p.kind(*a) {
                let v = self.eval(*v, env, d);
                match v {
                    Val::List(_) | Val::Array(..) => out.extend(self.each(&v, d)),
                    _ => break,
                }
            } else {
                out.push(self.eval(*a, env, d));
            }
        }
        out
    }

    pub fn apply(&self, f: &Val, args: Vec<Val>, this: Option<Val>, d: u32) -> Val {
        if !self.spend(d) {
            return unknown("");
        }
        match f {
            Val::Function(func, env, t) => {
                let mut e = env.as_ref();
                let mut deep = 0;
                while let Some(fr) = e {
                    deep += 1;
                    if fr.func == *func || deep > 24 {
                        self.looped.set(true);
                        return unknown("");
                    }
                    e = fr.up.as_ref();
                }
                let fr = Some(Rc::new(Frame {
                    func: *func,
                    args,
                    this: this.or_else(|| t.as_deref().cloned()),
                    up: env.clone(),
                }));
                let returns = &self.p.funcs[*func as usize].returns;
                Val::any(
                    returns
                        .iter()
                        .take(5)
                        .map(|r| self.eval(*r, &fr, d + 1))
                        .collect::<Vec<_>>(),
                )
            }
            Val::Any(v) => Val::any(
                v.iter()
                    .filter(|f| matches!(f, Val::Function(..)))
                    .map(|f| self.apply(f, args.clone(), None, d + 1))
                    .collect::<Vec<_>>(),
            ),
            _ => unknown(""),
        }
    }

    fn parts(&self, v: &Val) -> Vec<Part> {
        match v {
            Val::Str(p) => p.to_vec(),
            Val::Num(n) => vec![Part::Lit(format!("{n}"))],
            Val::Param(f, i, path) => vec![Part::Param(*f, *i, path.clone())],
            Val::Unknown(h) => vec![Part::Hole(h.clone())],
            Val::Global(g) => vec![Part::Hole(g.clone())],
            Val::Missing => vec![],
            Val::Bool(b) => vec![Part::Lit(b.to_string())],
            _ => vec![Part::Hole("".into())],
        }
    }

    /// Strings end to end, every way they could be.
    pub fn concat(&self, vals: &[Val]) -> Val {
        let mut out: Vec<Vec<Part>> = vec![Vec::new()];
        for v in vals {
            let ways = v.ways();
            let mut next = Vec::new();
            for base in &out {
                for w in &ways {
                    if next.len() >= WAYS {
                        break;
                    }
                    let mut b = base.clone();
                    for p in self.parts(w) {
                        match (b.last_mut(), p) {
                            (Some(Part::Lit(a)), Part::Lit(s)) => a.push_str(&s),
                            (_, p) => b.push(p),
                        }
                    }
                    next.push(b);
                }
            }
            out = next;
        }
        Val::any(out.into_iter().map(|p| Val::Str(Rc::new(p))))
    }

    /// `new URL(a, base)`.
    fn join(&self, a: &Val, base: &Val) -> Val {
        let whole = match a {
            Val::Str(p) => matches!(p.first(), Some(Part::Lit(s)) if s.contains("://")),
            _ => false,
        };
        if whole {
            a.clone()
        } else {
            self.concat(&[base.clone(), a.clone()])
        }
    }

    /// The names an object holds, as far as they're known.
    pub fn keys(&self, v: &Val) -> Vec<(String, Node, Env)> {
        let mut out = Vec::new();
        for v in v.ways() {
            if let Val::Object(n, env) = &v
                && let Kind::Object(props) = self.p.kind(*n)
            {
                for p in props.iter() {
                    match &p.key {
                        Key::Name(k) => out.push((k.to_string(), p.value, env.clone())),
                        Key::Spread => {
                            let inner = self.eval(p.value, env, 8);
                            if let Val::Object(m, _) = &inner
                                && m != n
                            {
                                out.extend(self.keys(&inner));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        out
    }
}
