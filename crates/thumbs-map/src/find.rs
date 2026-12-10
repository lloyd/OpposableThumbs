//! The requests a web app's code can make.  A request starts somewhere
//! plain (`fetch`, `XMLHttpRequest`, `x.post(url, body)`, `{method, url}`),
//! usually inside a function that takes the path from its caller.  So each
//! is followed back: where the path or the method is a parameter, every
//! call of that function is asked what it passes, until the path is known.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use crate::eval::{Env, Frame, Part, Val, World};
use crate::ir::{Func, Kind, Node};
use crate::{Op, Protocol};

/// Callers of callers of a request followed.
const BACK: u32 = 7;
/// Calls asked about one request, and about all of them.
const ASKED: usize = 20_000;
/// Calls of one method name, past which the name is too common to follow.
const COMMON: usize = 4_000;

const VERBS: &[(&str, &str)] = &[
    ("get", "GET"),
    ("post", "POST"),
    ("put", "PUT"),
    ("patch", "PATCH"),
    ("delete", "DELETE"),
    ("del", "DELETE"),
    ("remove", "DELETE"),
    ("head", "HEAD"),
    ("getjson", "GET"),
    ("postjson", "POST"),
    ("putjson", "PUT"),
    ("patchjson", "PATCH"),
    ("deletejson", "DELETE"),
];

/// Names of an object's property that hold a request's address.
const ADDRESS: &[&str] = &["url", "path", "uri", "endpoint", "route", "pathname"];
/// Calls with a path and a method that show a function sends.
const LEARN: usize = 5;
const HOW: &[&str] = &["method", "type", "verb", "httpMethod", "http_method"];

fn verb(name: &str) -> Option<&'static str> {
    let l = name
        .trim_start_matches(['$', '_', '#'])
        .to_ascii_lowercase();
    VERBS.iter().find(|(n, _)| *n == l).map(|(_, m)| *m)
}

pub fn http(s: &str) -> Option<&'static str> {
    const M: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"];
    let u = s.to_ascii_uppercase();
    M.iter().find(|m| **m == u).copied()
}

struct Request {
    method: Option<Val>,
    url: Val,
    body: Option<Val>,
    query: Option<Val>,
    headers: Option<Val>,
    /// How much its shape says it's a request: 3 is `fetch`.
    sure: u8,
}

/// Something called, as nearly as the code says which.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Who {
    Func(Func),
    Sym(u32),
    Name(Box<str>),
}

pub struct Finder<'w> {
    w: &'w World,
    /// Calls by the function they call.
    sites: HashMap<Func, Vec<(Node, Option<Func>)>>,
    /// Calls by the method's name, where what it's called on isn't known.
    named: HashMap<Box<str>, Vec<(Node, Option<Func>)>>,
    asked: usize,
    out: BTreeMap<(String, String), Op>,
    /// Functions seen sending, by how often: their other calls send too.
    senders: HashMap<Who, usize>,
    /// What's called on each thing, by its name: a client posts, a map has.
    methods: HashMap<Who, BTreeSet<Box<str>>>,
    /// Where each was found.
    from: BTreeMap<(String, String), BTreeSet<Node>>,
    /// Calls with an address in them and nothing to say how it's sent.
    loose: Vec<(String, Node, Vec<Val>)>,
}

pub fn find(w: &World) -> Vec<Op> {
    let mut f = Finder {
        w,
        sites: HashMap::new(),
        named: HashMap::new(),
        asked: 0,
        out: BTreeMap::new(),
        loose: Vec::new(),
        senders: HashMap::new(),
        from: BTreeMap::new(),
        methods: HashMap::new(),
    };
    f.index();
    for (n, _) in w.p.calls.iter().chain(&w.p.objects) {
        f.asked = 0;
        f.follow(*n, *n, &None, 0, false);
    }
    f.sent();
    f.beside();
    f.learned();
    f.lazy();
    f.unhub();
    f.loose();
    whole(f.out.into_values().collect())
}

/// One call read two ways, by its looks and by following what it calls, can
/// give its path without and with what the callee puts in front.
fn whole(ops: Vec<Op>) -> Vec<Op> {
    let mut at: HashMap<(String, u32, String), Vec<String>> = HashMap::new();
    for o in &ops {
        at.entry((o.file.clone(), o.at, o.method.clone()))
            .or_default()
            .push(shape(&o.path));
    }
    ops.into_iter()
        .filter(|o| {
            let s = shape(&o.path);
            !at[&(o.file.clone(), o.at, o.method.clone())]
                .iter()
                .any(|l| l.len() > s.len() && l.ends_with(&s))
        })
        .collect()
}

impl<'w> Finder<'w> {
    fn index(&mut self) {
        for (n, func) in &self.w.p.calls {
            let (Kind::Call(c, _) | Kind::New(c, _)) = self.w.p.kind(*n) else {
                continue;
            };
            let mut known = false;
            for v in self.w.ask(*c, &None).ways() {
                match v {
                    Val::Function(f, ..) => {
                        self.sites.entry(f).or_default().push((*n, *func));
                        known = true;
                    }
                    Val::Class(k, _) => {
                        if let Some(f) = self.w.p.classes[k as usize].constructor {
                            self.sites.entry(f).or_default().push((*n, *func));
                        }
                        known = true;
                    }
                    _ => {}
                }
            }
            if let Kind::Member(o, k) = self.w.p.kind(*c) {
                let key = match self.w.p.kind(*o) {
                    Kind::Id(s) => Some(Who::Sym(*s)),
                    Kind::Member(_, k) if k.len() > 2 || k.starts_with('#') => {
                        Some(Who::Name(k.clone()))
                    }
                    Kind::Call(c, _) => self.who(*c).pop(),
                    _ => None,
                };
                if let Some(key) = key {
                    self.methods.entry(key).or_default().insert(k.clone());
                }
            }
            if !known && let Kind::Member(_, k) = self.w.p.kind(*c) {
                self.named.entry(k.clone()).or_default().push((*n, *func));
            }
        }
    }

    /// The path at the bottom of calls that fill it in: `url("/a/:id")` and
    /// then `.replace(":id", id)`, whatever `url` does.
    fn peel(&self, n: Node, d: u32) -> Option<Val> {
        if d > 6 {
            return None;
        }
        let here = || {
            self.w.refuel();
            let v = self.w.ask(n, &None);
            let t = v.text()?;
            (t.starts_with('/') && t.len() > 4 && t[1..].contains('/')).then_some(v)
        };
        match self.w.p.kind(n) {
            Kind::Str(_) | Kind::Concat(_) => here(),
            Kind::Call(c, args) => {
                let on = match self.w.p.kind(*c) {
                    Kind::Member(o, k) if &**k == "replace" => self.peel(*o, d + 1),
                    _ => None,
                };
                on.or_else(|| args.iter().take(2).find_map(|a| self.peel(*a, d + 1)))
            }
            Kind::Id(s) => here().or_else(|| {
                let defs = &self.w.p.syms[*s as usize];
                defs.iter().take(3).find_map(|n| self.peel(*n, d + 1))
            }),
            Kind::Member(..) => here(),
            _ => None,
        }
    }

    fn who(&self, n: Node) -> Vec<Who> {
        let mut out: Vec<Who> = self
            .w
            .ask(n, &None)
            .ways()
            .into_iter()
            .filter_map(|v| match v {
                Val::Function(f, ..) => Some(Who::Func(f)),
                Val::Global(g) => Some(Who::Name((&*g).into())),
                _ => None,
            })
            .collect();
        if out.is_empty() {
            match self.w.p.kind(n) {
                Kind::Id(s) => out.push(Who::Sym(*s)),
                Kind::Member(_, k) if k.len() > 2 => out.push(Who::Name(k.clone())),
                _ => {}
            }
        }
        out
    }

    /// What a method's called on: 2 for a client of some API, 0 for a map or
    /// a set, 1 when it doesn't say.
    fn client(&self, o: Node) -> u8 {
        let key = match self.w.p.kind(o) {
            Kind::Id(s) => Who::Sym(*s),
            // A `#name` is the class's own, however short.
            Kind::Member(_, k) if k.len() > 2 || k.starts_with('#') => Who::Name(k.clone()),
            Kind::Call(c, _) => match self.who(*c).pop() {
                Some(w) => w,
                None => return 1,
            },
            _ => return 1,
        };
        let Some(m) = self.methods.get(&key) else {
            return 1;
        };
        let has = |l: &[&str]| l.iter().filter(|x| m.contains(**x)).count();
        if has(&["post", "put", "patch"]) > 0 {
            2
        } else if has(&[
            "set",
            "has",
            "add",
            "clear",
            "entries",
            "keys",
            "append",
            "subscribe",
            "unsubscribe",
            "forEach",
        ]) > 0
        {
            0
        } else {
            1
        }
    }

    /// Request `n` as its function was called in `env`; `top` is the call
    /// the search began from, or the caller it has got back to.
    fn follow(&mut self, n: Node, top: Node, env: &Env, back: u32, guess: bool) {
        self.w.refuel();
        for mut r in self.requests(n, env) {
            if guess {
                r.sure = r.sure.min(1);
            }
            let ways = r.url.ways();
            let methods: Vec<Val> = r.method.clone().map_or(vec![], |m| m.ways());
            let mut want: Option<Func> = None;
            for url in &ways {
                let Some(parts) = parts(url) else { continue };
                // `"/api" + path` is nowhere yet: the rest is the caller's.
                let open = matches!(&parts[..], [.., Part::Lit(l), Part::Param(..)]
                    if !l.ends_with(['/', '=', '?', '&', '-', '.', ':', '_']));
                if !(open && leading(&parts).is_some())
                    && let Some((base, path)) = address(&parts, r.sure)
                {
                    let ms: Vec<String> = methods
                        .iter()
                        .filter_map(|m| m.text())
                        .filter_map(|m| http(&m).map(String::from))
                        .collect();
                    let by = methods.iter().find_map(|m| match m {
                        Val::Param(f, ..) => Some(*f),
                        _ => None,
                    });
                    // `get: make("GET")` is one function for every method; the
                    // call that has the path says which, `client.get({url})`.
                    let said = match self.w.p.kind(top) {
                        Kind::Call(c, _) if top != n => match self.w.p.kind(*c) {
                            Kind::Member(_, k) => match &**k {
                                "get" => Some("GET"),
                                "post" => Some("POST"),
                                "put" => Some("PUT"),
                                "patch" => Some("PATCH"),
                                "delete" => Some("DELETE"),
                                _ => None,
                            },
                            _ => None,
                        },
                        _ => None,
                    };
                    match (ms.is_empty(), by) {
                        (true, Some(_)) if said.is_some() => {
                            self.keep(said.unwrap_or("GET"), &base, &path, &r, top)
                        }
                        // Options nobody is seen passing leave `fetch` reading.
                        (true, Some(f)) if back < BACK && !self.called(f) => {
                            self.keep("GET", &base, &path, &r, top)
                        }
                        (true, Some(f)) if back < BACK => {
                            want.get_or_insert(f);
                        }
                        (true, None) if r.method.as_ref().is_some_and(|m| m.known()) => {}
                        // The call that has the path says which, if it does.
                        (true, _) => {
                            let own = said.filter(|_| self.passes(top, &path));
                            self.keep(own.unwrap_or("GET"), &base, &path, &r, top)
                        }
                        // A guess found some function's method; the call
                        // that passes the path names its own.
                        _ if guess
                            && said.is_some_and(|s| !ms.iter().any(|m| m == s))
                            && self.passes(top, &path) =>
                        {
                            self.keep(said.unwrap_or("GET"), &base, &path, &r, top)
                        }
                        _ => {
                            for m in ms {
                                self.keep(&m, &base, &path, &r, top);
                            }
                        }
                    }
                }
                // A path that starts with, or is, what the caller passes.
                if let Some(f) = leading(&parts) {
                    want.get_or_insert(f);
                }
            }
            if let Some(f) = want
                && back < BACK
            {
                self.callers(n, f, env, back, guess);
            }
        }
    }

    /// Whether any call of `f` is known, by itself or by its name.
    fn called(&self, f: Func) -> bool {
        self.sites.get(&f).is_some_and(|s| !s.is_empty())
            || self.w.p.funcs[f as usize]
                .name
                .as_ref()
                .is_some_and(|n| n.len() > 1 && self.named.get(n).is_some_and(|m| !m.is_empty()))
    }

    /// Whether a call's first argument is this path.
    fn passes(&mut self, call: Node, path: &str) -> bool {
        let Kind::Call(_, args) = self.w.p.kind(call) else {
            return false;
        };
        let args = args.clone();
        let vals = self.w.arguments(&args, &None, 4);
        vals.first().is_some_and(|v| {
            v.ways().iter().any(|w| {
                parts(w)
                    .and_then(|p| address(&p, 2))
                    .is_some_and(|(_, p)| shape(&p) == shape(path))
            })
        })
    }

    fn callers(&mut self, n: Node, f: Func, env: &Env, back: u32, guess: bool) {
        let mut sites = self.sites.get(&f).cloned().unwrap_or_default();
        let known = sites.len();
        let info = &self.w.p.funcs[f as usize];
        if let Some(name) = &info.name
            && name.len() > 1
            && let Some(more) = self.named.get(name)
            && more.len() < COMMON
            // One guess to a chain: two multiply.
            && !guess
        {
            sites.extend(more.iter().copied());
        }
        for (i, (site, _)) in sites.into_iter().enumerate() {
            if site == n || self.asked > ASKED {
                continue;
            }
            self.asked += 1;
            let (Kind::Call(c, args) | Kind::New(c, args)) = self.w.p.kind(site) else {
                continue;
            };
            self.w.refuel();
            let vals = self.w.arguments(args, &None, 4);
            // A call that only shares a name, and passes no path, isn't one.
            let slashed = |v: &Val| {
                parts(v).is_some_and(|p| {
                    matches!(p.first(), Some(Part::Lit(l)) if l.contains('/') && !l.contains(' '))
                        || p.len() > 1
                            && p.iter()
                                .any(|x| matches!(x, Part::Lit(l) if l.starts_with('/')))
                })
            };
            if i >= known
                && !vals.iter().any(|v| {
                    slashed(v)
                        || ADDRESS
                            .iter()
                            .any(|k| matches!(v, Val::Object(..)) && slashed(&self.w.get(v, k, 2)))
                })
            {
                continue;
            }
            // Calls that pass nothing like an address aren't this one's.
            let this = match self.w.p.kind(*c) {
                Kind::Member(o, _) => Some(self.w.ask(*o, &None)).filter(|v| v.known()),
                _ => None,
            };
            let mut vals = vals;
            vals.resize(vals.len().max(info.params as usize), Val::Missing);
            let fr: Env = Some(Rc::new(Frame {
                func: f,
                args: vals,
                this,
                up: env.clone(),
            }));
            // Stop going round: the same function twice on the way back.
            let mut e = env.as_ref();
            let mut round = false;
            while let Some(x) = e {
                round |= x.func == f;
                e = x.up.as_ref();
            }
            if !round {
                self.follow(n, site, &fr, back + 1, guess || i >= known);
            }
        }
    }

    /// What `n` would send, if it's a request at all.
    fn requests(&mut self, n: Node, env: &Env) -> Vec<Request> {
        let w = self.w;
        match w.p.kind(n) {
            Kind::Object(_) => {
                if env.is_some() {
                    return vec![];
                }
                let o = Val::Object(n, env.clone());
                self.described(&o, false).into_iter().collect()
            }
            Kind::New(c, args) => match w.p.kind(*c) {
                Kind::Global(g) if &**g == "Request" && !args.is_empty() => {
                    vec![self.fetch(args, env, 3)]
                }
                Kind::Global(g) if &**g == "EventSource" && !args.is_empty() => vec![Request {
                    method: None,
                    url: w.ask(args[0], env),
                    body: None,
                    query: None,
                    headers: None,
                    sure: 3,
                }],
                _ => vec![],
            },
            Kind::Call(c, args) if !args.is_empty() => {
                let name = w.called(*c);
                let low = name.to_ascii_lowercase();
                if low == "fetch" || low.ends_with("fetch") || low.starts_with("fetch") {
                    let first = w.ask(args[0], env);
                    if matches!(first, Val::Object(..)) {
                        return self.described(&first, true).into_iter().collect();
                    }
                    let r = self.fetch(args, env, if low == "fetch" { 3 } else { 2 });
                    return vec![r];
                }
                if low == "open" && args.len() >= 2 {
                    let m = w.ask(args[0], env);
                    let ok = m.text().is_some_and(|t| http(&t).is_some())
                        || matches!(m, Val::Param(..) | Val::Any(_))
                        || matches!(&m, Val::Unknown(h) if &**h == "method");
                    if ok {
                        return vec![Request {
                            method: Some(m),
                            url: w.ask(args[1], env),
                            body: None,
                            query: None,
                            headers: None,
                            sure: 3,
                        }];
                    }
                    return vec![];
                }
                let is_member = matches!(w.p.kind(*c), Kind::Member(..));
                let on = match w.p.kind(*c) {
                    Kind::Member(o, _) => self.client(*o),
                    _ => 1,
                };
                if is_member
                    && on > 0
                    && let Some(m) = verb(&name)
                {
                    let url = w.ask(args[0], env);
                    if matches!(url, Val::Object(..)) {
                        return self
                            .described(&url, true)
                            .map(|mut r| {
                                r.method = Some(crate::eval::lit(m));
                                r
                            })
                            .into_iter()
                            .collect();
                    }
                    let url = match parts(&url).and_then(|p| address(&p, 2)) {
                        None if env.is_none() => self.peel(args[0], 0).unwrap_or(url),
                        _ => url,
                    };
                    let second = args.get(1).map(|a| w.ask(*a, env));
                    let writes = matches!(m, "POST" | "PUT" | "PATCH");
                    let opts = if writes {
                        args.get(2).map(|a| w.ask(*a, env))
                    } else {
                        second.clone()
                    };
                    let from =
                        |k: &str| opts.as_ref().map(|o| w.get(o, k, 2)).filter(|v| v.known());
                    let body = if writes { second.clone() } else { from("data") };
                    let query = from("params")
                        .or_else(|| from("query"))
                        .or_else(|| from("searchParams"))
                        .or(if m == "GET" { second } else { None });
                    return vec![Request {
                        method: Some(crate::eval::lit(m)),
                        url,
                        body,
                        query,
                        headers: from("headers"),
                        sure: on,
                    }];
                }
                // f("POST", "/x", body), f("/x", "POST")
                let vals: Vec<Val> = args.iter().take(3).map(|a| w.ask(*a, env)).collect();
                if let Some(i) = vals.iter().take(2).position(|v| {
                    v.ways()
                        .iter()
                        .all(|v| v.text().is_some_and(|t| http(&t) == Some(t.as_str())))
                }) && let Some(url) = vals.get(1 - i)
                {
                    return vec![Request {
                        method: Some(vals[i].clone()),
                        url: url.clone(),
                        body: vals.get(2).cloned(),
                        query: None,
                        headers: None,
                        sure: 1,
                    }];
                }
                // f("/x", {method: "POST"}), whoever f is.
                w.refuel();
                if let Some(o @ Val::Object(..)) = vals.get(1)
                    && HOW.iter().any(|k| {
                        w.get(o, k, 2)
                            .ways()
                            .iter()
                            .any(|m| m.text().is_some_and(|t| http(&t).is_some()))
                    })
                    && parts(&vals[0]).is_some()
                {
                    let mut r = self.fetch(args, env, 2);
                    r.method = HOW.iter().map(|k| w.get(o, k, 2)).find(|v| v.known());
                    if env.is_none() && parts(&vals[0]).is_some_and(|p| address(&p, 1).is_some()) {
                        for c in self.who(*c) {
                            *self.senders.entry(c).or_default() += 1;
                        }
                    }
                    return vec![r];
                }
                if let Val::Object(..) = &vals[0] {
                    let asks = [
                        "request", "ajax", "axios", "send", "call", "http", "api", "query", "json",
                    ]
                    .iter()
                    .any(|s| low.contains(s));
                    return self.described(&vals[0], asks).into_iter().collect();
                }
                if low == "request" || low.ends_with("request") || low == "ajax" || low == "axios" {
                    return vec![self.fetch(args, env, 2)];
                }
                if env.is_none()
                    && let Some(p) = parts(&vals[0])
                    && let Some((_, path)) = address(&p, 1)
                {
                    self.loose.push((path, n, vals));
                }
                vec![]
            }
            _ => vec![],
        }
    }

    /// `f(url, {method, body})`.
    fn fetch(&self, args: &[Node], env: &Env, sure: u8) -> Request {
        let w = self.w;
        let opts = args.get(1).map(|a| w.ask(*a, env));
        let from = |k: &str| opts.as_ref().map(|o| w.get(o, k, 2)).filter(|v| v.known());
        Request {
            // A client's own `fetch(url, "POST", body)`.
            method: from("method").or_else(|| {
                let says = |v: &Val| v.text().is_some_and(|t| http(&t).is_some());
                opts.clone().filter(|o| o.ways().iter().all(says))
            }),
            url: w.ask(args[0], env),
            body: from("body")
                .or_else(|| from("data"))
                .or_else(|| from("json")),
            query: from("params").or_else(|| from("query")),
            headers: from("headers"),
            sure,
        }
    }

    /// `{method, url, body}`.  Passed to something that sends (`asks`), the
    /// address alone is enough.
    fn described(&self, o: &Val, asks: bool) -> Option<Request> {
        let w = self.w;
        let keys = w.keys(o);
        let has = |k: &str| keys.iter().any(|(n, ..)| n == k);
        let address = ADDRESS.iter().find(|k| has(k))?;
        let how = HOW.iter().find(|k| has(k));
        let get = |k: &str| Some(w.get(o, k, 2)).filter(|v| v.known());
        let method = how.and_then(|k| get(k));
        let says = method.as_ref().is_some_and(|m| {
            m.ways()
                .iter()
                .any(|m| m.text().is_some_and(|t| http(&t).is_some()))
        });
        let passes = matches!(method, Some(Val::Param(..)));
        if !(says || asks && (method.is_none() || passes)) {
            return None;
        }
        Some(Request {
            method: if says || passes { method } else { None },
            url: get(address)?,
            body: get("body")
                .or_else(|| get("data"))
                .or_else(|| get("json"))
                .or_else(|| get("payload")),
            query: get("params").or_else(|| get("query")).or_else(|| get("qs")),
            headers: get("headers"),
            sure: if says { 2 } else { 1 },
        })
    }

    fn keep(&mut self, method: &str, base: &str, path: &str, r: &Request, top: Node) {
        self.w.refuel();
        let (path, in_path) = split(path);
        self.from
            .entry((method.to_string(), shape(&path)))
            .or_default()
            .insert(top);
        let at = self.w.p.at[top as usize];
        let op = self
            .out
            .entry((method.to_string(), shape(&path)))
            .or_insert_with(|| Op {
                protocol: Protocol::Rest,
                method: method.into(),
                base: base.into(),
                path: path.clone(),
                file: self.w.p.files[at.0 as usize].url.clone(),
                at: at.1,
                sure: r.sure,
                ..Op::default()
            });
        if names(&path) > names(&op.path) {
            op.path = path;
        }
        op.sure = op.sure.max(r.sure);
        op.seen += 1;
        if op.base.is_empty()
            || op.base.starts_with('{') && !base.is_empty() && !base.starts_with('{')
        {
            op.base = base.into();
        }
        let add = |list: &mut Vec<String>, k: String| {
            if word(&k) && !list.contains(&k) && list.len() < 60 {
                list.push(k);
            }
        };
        for q in in_path {
            add(&mut op.query, q);
        }
        if let Some(q) = &r.query {
            const CONFIG: &[&str] = &[
                "headers",
                "signal",
                "params",
                "responseType",
                "cache",
                "credentials",
                "timeout",
                "method",
                "withCredentials",
                "query",
                "body",
            ];
            for (k, ..) in self.w.keys(q) {
                if !CONFIG.contains(&k.as_str()) {
                    add(&mut op.query, k);
                }
            }
        }
        if let Some(b) = &r.body {
            for (k, ..) in self.w.keys(b) {
                add(&mut op.body, k);
            }
        }
        if let Some(h) = &r.headers {
            for (k, n, e) in self.w.keys(h) {
                if let Some(v) = self.w.ask(n, &e).text() {
                    op.headers.entry(k).or_insert(v);
                }
            }
        }
    }

    /// A call that every request goes through is asked about with every
    /// method and every path, which says nothing of which go together.  What
    /// only such calls gave goes, where a plainer one knows the path.
    fn unhub(&mut self) {
        let mut sites: HashMap<Node, (BTreeSet<&str>, BTreeSet<&str>)> = HashMap::new();
        for ((m, p), at) in &self.from {
            for n in at {
                let s = sites.entry(*n).or_default();
                s.0.insert(m);
                s.1.insert(p);
            }
        }
        let hub = |n: &Node| {
            let (m, p) = &sites[n];
            m.len() > 2 && p.len() > 2 || m.len() > 1 && p.len() > 8
        };
        let many = |n: &Node| sites[n].1.len() > 40;
        let plain: BTreeSet<&str> = self
            .from
            .iter()
            .filter(|(_, at)| !at.iter().all(|n| hub(n) || many(n)))
            .map(|((_, p), _)| p.as_str())
            .collect();
        // A path may have gained what a wrapper puts in front.
        let known = |p: &str| {
            plain.contains(p)
                || p.match_indices('/')
                    .any(|(i, _)| i > 0 && plain.contains(&p[i..]))
        };
        let gone: Vec<(String, String)> = self
            .from
            .iter()
            .filter(|((_, p), at)| at.iter().all(|n| hub(n) || many(n)) && known(p))
            .map(|(k, _)| k.clone())
            .collect();
        for k in gone {
            self.out.remove(&k);
        }
        // Where a call was first seen may be the hub; say a plainer place,
        // so two paths through one hub aren't read as one call.
        for (k, op) in self.out.iter_mut() {
            if let Some(n) = self
                .from
                .get(k)
                .and_then(|at| at.iter().find(|n| !hub(n) && !many(n)))
            {
                let at = self.w.p.at[*n as usize];
                op.file = self.w.p.files[at.0 as usize].url.clone();
                op.at = at.1;
            }
        }
    }

    /// A function too tangled to read is known by its use: one often given a
    /// path and a method sends, and sends when it's given a path alone.
    fn learned(&mut self) {
        let mut sites: Vec<(Func, Vec<Node>)> = self
            .sites
            .iter()
            .filter(|(_, v)| v.len() >= LEARN)
            .map(|(f, v)| (*f, v.iter().map(|x| x.0).collect()))
            .collect();
        sites.sort();
        for (_, calls) in sites {
            let mut asks: Vec<(Node, Vec<Val>, Option<Val>)> = Vec::new();
            let mut methods = 0;
            for n in calls {
                let Kind::Call(_, args) = self.w.p.kind(n) else {
                    continue;
                };
                self.w.refuel();
                let vals = self.w.arguments(args, &None, 4);
                let Some(url) = vals.first() else { continue };
                let urls: Vec<Val> = url
                    .ways()
                    .into_iter()
                    .filter(|v| {
                        parts(v).is_some_and(|p| {
                            matches!(p.first(), Some(Part::Lit(l))
                            if l.starts_with('/') && l.len() > 2 && !l.contains(' '))
                        })
                    })
                    .collect();
                if urls.is_empty() {
                    continue;
                }
                let opts = vals
                    .get(1)
                    .filter(|v| matches!(v, Val::Object(..)))
                    .cloned();
                let said = opts
                    .as_ref()
                    .and_then(|o| HOW.iter().map(|k| self.w.get(o, k, 2)).find(|v| v.known()));
                let http = said
                    .as_ref()
                    .is_some_and(|m| m.text().is_some_and(|t| http(&t).is_some()));
                methods += http as usize;
                // A method that isn't one can't be guessed at.
                if said.is_none() || http {
                    asks.push((n, urls, opts));
                }
            }
            if methods < LEARN {
                continue;
            }
            for (n, urls, opts) in asks {
                self.w.refuel();
                let get = |k: &str| {
                    let o = opts.as_ref()?;
                    Some(self.w.get(o, k, 2)).filter(|v| v.known())
                };
                let r = Request {
                    method: None,
                    url: Val::Missing,
                    body: get("body").or_else(|| get("data")),
                    query: get("params"),
                    headers: get("headers"),
                    sure: 2,
                };
                let m = HOW
                    .iter()
                    .find_map(|k| get(k))
                    .and_then(|v| v.text())
                    .and_then(|t| http(&t))
                    .unwrap_or("GET");
                for url in urls {
                    if let Some((base, path)) = parts(&url).and_then(|p| address(&p, 2)) {
                        self.keep(m, &base, &path, &r, n);
                    }
                }
            }
        }
    }

    /// Endpoints a cache calls when it wants them: `{query: () => ({url})}`.
    /// With no method, they read.
    fn lazy(&mut self) {
        for (n, _) in &self.w.p.objects {
            let Kind::Object(props) = self.w.p.kind(*n) else {
                continue;
            };
            for p in props.iter() {
                let (crate::ir::Key::Name(k), Kind::Function(f)) = (&p.key, self.w.p.kind(p.value))
                else {
                    continue;
                };
                if !matches!(&**k, "query" | "queryFn") {
                    continue;
                }
                for r in self.w.p.funcs[*f as usize].returns.clone() {
                    self.w.refuel();
                    let v = self.w.ask(r, &None);
                    let asked = match &v {
                        Val::Object(..) if HOW.iter().any(|k| self.w.get(&v, k, 2).known()) => None,
                        Val::Object(..) => self.described(&v, true),
                        _ => Some(Request {
                            method: None,
                            url: v.clone(),
                            body: None,
                            query: None,
                            headers: None,
                            sure: 1,
                        }),
                    };
                    let Some(q) = asked else { continue };
                    for url in q.url.ways() {
                        // Elsewhere a `query` gives a word or GraphQL.
                        let slash = parts(&url)
                            .is_some_and(|p| matches!(p.first(), Some(Part::Lit(l)) if l.contains('/') && !l.contains([' ', '{'])));
                        if slash
                            && let Some((base, path)) = parts(&url).and_then(|p| address(&p, 1))
                        {
                            self.keep("GET", &base, &path, &q, r);
                        }
                    }
                }
            }
        }
    }

    /// The other calls of functions that were seen sending.
    fn sent(&mut self) {
        for (path, n, vals) in self.loose.clone() {
            let Kind::Call(c, args) = self.w.p.kind(n) else {
                continue;
            };
            if !self
                .who(*c)
                .iter()
                .any(|c| self.senders.get(c).is_some_and(|k| *k > 1))
            {
                continue;
            }
            let Some((base, _)) = parts(&vals[0]).and_then(|p| address(&p, 1)) else {
                continue;
            };
            let mut r = self.fetch(args, &None, 2);
            if r.query.is_none() {
                r.query = r.body.take();
            }
            self.keep("GET", &base, &path, &r, n);
        }
    }

    /// Generated clients build the address and the options apart: in a
    /// function with one address and one `{method}`, they belong together.
    fn beside(&mut self) {
        let mut by: HashMap<Func, Vec<(Node, &'static str)>> = HashMap::new();
        for (n, func) in &self.w.p.objects {
            let Kind::Object(props) = self.w.p.kind(*n) else {
                continue;
            };
            if props
                .iter()
                .any(|p| matches!(&p.key, crate::ir::Key::Name(k) if ADDRESS.contains(&&**k)))
            {
                continue;
            }
            for p in props.iter() {
                if let (crate::ir::Key::Name(k), Kind::Str(m)) = (&p.key, self.w.p.kind(p.value))
                    && &**k == "method"
                    && let (Some(m), Some(f)) = (http(m), func)
                {
                    by.entry(*f).or_default().push((*n, m));
                }
            }
        }
        for (f, methods) in by {
            let info = &self.w.p.funcs[f as usize];
            let m = methods[0].1;
            if methods.iter().any(|x| x.1 != m) || info.end - info.node > 2000 {
                continue;
            }
            let mut found: Vec<(String, String)> = Vec::new();
            let mut parent = BTreeSet::new();
            for n in info.node..info.end {
                if let Kind::Concat(v) = self.w.p.kind(n) {
                    parent.extend(v.iter().copied());
                }
            }
            for n in info.node..info.end {
                let text = match self.w.p.kind(n) {
                    Kind::Str(s) => s.starts_with('/'),
                    Kind::Concat(_) => true,
                    _ => false,
                };
                if text
                    && !parent.contains(&n)
                    && let Some(p) = parts(&self.w.ask(n, &None))
                    && let Some((base, path)) = address(&p, 1)
                    && !found.iter().any(|x| x.1 == path)
                {
                    found.push((base, path));
                }
            }
            if let [(base, path)] = found.as_slice() {
                let r = Request {
                    method: None,
                    url: Val::Missing,
                    body: None,
                    query: None,
                    headers: None,
                    sure: 2,
                };
                let (base, path) = (base.clone(), path.clone());
                self.keep(m, &base, &path, &r, methods[0].0);
            }
        }
    }

    /// Addresses passed to who knows what count when they sit under a path
    /// requests are known to use.
    fn loose(&mut self) {
        let mut under: BTreeMap<String, usize> = BTreeMap::new();
        for (_, path) in self.out.keys() {
            *under.entry(prefix(path)).or_default() += 1;
        }
        let total: usize = under.values().sum();
        let have: BTreeSet<String> = self.out.keys().map(|(_, p)| p.clone()).collect();
        for (path, n, vals) in std::mem::take(&mut self.loose) {
            let (p, _) = split(&path);
            let pre = prefix(&p);
            let usual = under.get(&pre).copied().unwrap_or(0);
            let api = pre.contains("api") || pre.starts_with("/v");
            if have.contains(&shape(&p)) || !(usual * 20 > total && usual > 4 && api) {
                continue;
            }
            let body = vals.get(1).cloned();
            let r = Request {
                method: None,
                url: vals[0].clone(),
                body: None,
                query: body,
                headers: None,
                sure: 0,
            };
            self.keep("GET", "", &path, &r, n);
        }
    }
}

/// A path with its holes unnamed: two that differ only there are one.
pub fn shape(path: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for c in path.chars() {
        match c {
            '{' => {
                inside = true;
                out.push_str("{}");
            }
            '}' => inside = false,
            c if !inside => out.push(c),
            _ => {}
        }
    }
    out
}

/// How well a path's holes are named: by what they identify.
fn names(path: &str) -> usize {
    path.split('{')
        .skip(1)
        .filter_map(|h| h.split('}').next())
        .map(|n| {
            let l = n.to_ascii_lowercase();
            let says = ["id", "slug", "uuid", "key", "name", "token", "code"]
                .iter()
                .any(|e| l.ends_with(e));
            // The name made up from the segment before has an underscore.
            says as usize * 2 + (says && !n.contains('_')) as usize
        })
        .sum()
}

fn prefix(path: &str) -> String {
    path.split('/').take(2).collect::<Vec<_>>().join("/")
}

pub fn word(k: &str) -> bool {
    !k.is_empty()
        && k.len() < 64
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-.$[]".contains(c))
}

fn parts(v: &Val) -> Option<Vec<Part>> {
    match v {
        Val::Str(p) => Some(p.to_vec()),
        Val::Param(f, i, path) => Some(vec![Part::Param(*f, *i, path.clone())]),
        _ => None,
    }
}

/// The function whose parameter a path starts with.
fn leading(parts: &[Part]) -> Option<Func> {
    for p in parts {
        match p {
            Part::Param(f, ..) => return Some(*f),
            Part::Lit(s) => {
                let s = s.split_once("://").map_or(s.as_str(), |(_, r)| r);
                let s = s.trim_start_matches('/');
                // `/api/` and then the parameter: what's after is the caller's.
                let words = s
                    .split('/')
                    .filter(|w| w.chars().any(|c| c.is_ascii_alphabetic()));
                if s.contains('/') && !s.ends_with('/') || words.count() > 2 {
                    return None;
                }
            }
            Part::Hole(_) => {}
        }
    }
    None
}

/// A path's name for a hole, from what the code calls it.
fn hole(name: &str) -> String {
    let last = name.rsplit('.').next().unwrap_or(name);
    let n: String = last
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    let n = n
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .to_string();
    // A minifier's name says nothing.
    const DULL: &[&str] = &[
        "value",
        "toString",
        "concat",
        "call",
        "current",
        "data",
        "params",
        "encodeURIComponent",
    ];
    if n.len() <= 2 && n != "id" || DULL.contains(&n.as_str()) {
        String::new()
    } else {
        n
    }
}

/// An address as its base and its path, when it is one.  A base is a host,
/// or a hole where one goes.
pub fn address(parts: &[Part], sure: u8) -> Option<(String, String)> {
    let mut s = String::new();
    let mut params = 0;
    for p in parts {
        match p {
            Part::Lit(t) => s.push_str(t),
            Part::Hole(h) => s.push_str(&format!("{{{}}}", hole(h))),
            Part::Param(_, _, path) => {
                params += 1;
                let name = path.last().map_or(String::new(), |p| hole(p));
                s.push_str(&format!("{{{name}}}"));
            }
        }
    }
    let _ = params;
    let s = s.trim();
    let (base, rest) = if let Some((scheme, r)) = s.split_once("://") {
        if !matches!(scheme, "https" | "http") && !scheme.ends_with('}') {
            return None;
        }
        let end = r.find('/').unwrap_or(r.len());
        (format!("{scheme}://{}", &r[..end]), r[end..].to_string())
    } else if let Some(r) = s
        .strip_prefix("//")
        .filter(|r| r.split('/').next().is_some_and(|h| h.contains('.')))
    {
        let end = r.find('/').unwrap_or(r.len());
        (format!("https://{}", &r[..end]), r[end..].to_string())
    } else if s.starts_with('{') {
        // Holes up front are the base.
        let mut i = 0;
        while s[i..].starts_with('{') {
            i += s[i..].find('}')? + 1;
        }
        (s[..i].to_string(), s[i..].to_string())
    } else {
        (String::new(), s.to_string())
    };
    let bare = !rest.starts_with('/');
    let rest_starts_word = rest.starts_with(|c: char| c.is_ascii_alphabetic());
    let path = if bare { format!("/{rest}") } else { rest };
    let only = path.split(['?', '#']).next().unwrap_or("");
    let ok = only
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/_-.{}:~@$%+,*()=;!".contains(c))
        && !only.contains("//")
        && !only
            .split('/')
            .any(|s| matches!(s, "true" | "false" | "null" | "undefined" | "NaN"))
        && only
            .split('/')
            .all(|seg| !seg[seg.len().min(1)..].contains(':') || seg.contains("{"))
        // A list joined into a string, or a storage key, ends a part with a
        // value after a comma or a colon: `a/${ids}` given `[1,2]`, `name:${user}`.
        && !only.split('/').any(|seg| {
            seg.ends_with('}')
                && seg
                    .rfind('{')
                    .is_some_and(|i| i > 0 && matches!(&seg[i - 1..i], "," | ":"))
        })
        // Where a window opens a link.
        && !matches!(only, "/_blank" | "/_self" | "/_parent" | "/_top")
        && path.len() < 300;
    let literal: String = {
        let mut depth = 0;
        only.chars()
            .filter(|c| {
                match c {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => return depth == 0,
                }
                false
            })
            .collect()
    };
    let letters = literal.chars().filter(|c| c.is_ascii_alphabetic()).count();
    const FILES: &[&str] = &[
        ".js", ".css", ".png", ".svg", ".jpg", ".gif", ".woff2", ".html", ".mp3", ".mp4", ".wasm",
        ".ico", ".webp", ".map", ".md", ".ts", ".tsx",
    ];
    let file = FILES.iter().any(|e| only.to_ascii_lowercase().ends_with(e));
    let mime = bare
        && base.is_empty()
        && [
            "text/",
            "application/",
            "image/",
            "audio/",
            "video/",
            "font/",
            "multipart/",
        ]
        .iter()
        .any(|m| s.starts_with(m));
    // Without a slash up front, only something that surely sends makes it a path.
    let shaped = if bare && base.is_empty() {
        (sure >= 3 || sure == 2 && literal[1..].contains('/'))
            && letters > 2
            && !s.starts_with("data:")
    } else if bare {
        // `{base}users` might be one; `{name}-move` isn't.
        sure >= 2 && rest_starts_word
    } else {
        letters > 1 || !base.is_empty() && base.contains("://") && sure >= 2
    };
    if !ok
        || file
        || mime
        || !shaped
        || s.starts_with('.')
        || s.starts_with('@')
        || only.contains("/.")
    {
        return None;
    }
    if !balanced(only) {
        return None;
    }
    Some((base, path))
}

fn balanced(s: &str) -> bool {
    let mut d = 0;
    for c in s.chars() {
        match c {
            '{' => d += 1,
            '}' => d -= 1,
            _ => {}
        }
        if !(0..=1).contains(&d) {
            return false;
        }
    }
    d == 0
}

/// A path and the names in its query, its holes named apart.
pub fn split(path: &str) -> (String, Vec<String>) {
    let (p, q) = path.split_once('?').unwrap_or((path, ""));
    let p = p.split('#').next().unwrap_or(p);
    let mut names: Vec<String> = Vec::new();
    let mut out = String::new();
    let mut before = String::new();
    for (i, seg) in p.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        // `:id` is how routes write a hole.
        let seg = match seg.strip_prefix(':') {
            Some(n) if !n.is_empty() => format!("{{{n}}}"),
            _ => seg.to_string(),
        };
        let mut rest = seg.as_str();
        while let Some(a) = rest.find('{') {
            let Some(b) = rest[a..].find('}').map(|b| a + b) else {
                break;
            };
            out.push_str(&rest[..a]);
            let mut name: String = rest[a + 1..b].to_string();
            if name.is_empty() {
                let one = before.trim_end_matches('s').replace('-', "_");
                name = if one.is_empty() {
                    "id".into()
                } else {
                    format!("{one}_id")
                };
            }
            let mut unique = name.clone();
            let mut k = 2;
            while names.contains(&unique) {
                unique = format!("{name}{k}");
                k += 1;
            }
            names.push(unique.clone());
            out.push_str(&format!("{{{unique}}}"));
            rest = &rest[b + 1..];
        }
        out.push_str(rest);
        if !seg.contains('{')
            && seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            before = seg;
        }
    }
    if out.len() > 1 {
        out = out.trim_end_matches('/').to_string();
    }
    // A hole glued to the end (`/users{query}`) is a query string.
    if let Some(i) = out.rfind('{')
        && i > 0
        && out.ends_with('}')
        && !out[..i].ends_with(['/', '-', '_', '.', ':', '=', ',', '('])
    {
        out.truncate(i);
    }
    let query = q
        .split('&')
        .filter_map(|kv| kv.split('=').next())
        .filter(|k| !k.contains(['{', '}']))
        .map(String::from)
        .filter(|k| word(k))
        .collect();
    (out, query)
}
