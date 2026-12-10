//! The GraphQL operations in an app's code, whole: the text of each, with
//! the fragments it uses.  A server that only takes operations it knows
//! takes these, as the app's own client would send them.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::eval::{Part, Val, World};
use crate::ir::{Kind, Node};
use crate::{Op, Protocol};

/// What's defined in a document: `query Name`, `fragment Name`.
struct Def {
    kind: String,
    name: String,
    text: String,
}

/// `text` cut into its definitions, when it's GraphQL.
fn defs(text: &str) -> Vec<Def> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() || b[i] == b',' {
            i += 1;
            continue;
        }
        if b[i] == b'#' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let word = |from: usize| -> (usize, &str) {
            let mut s = from;
            while s < b.len() && b[s].is_ascii_whitespace() {
                s += 1;
            }
            let mut e = s;
            while e < b.len() && (b[e].is_ascii_alphanumeric() || b[e] == b'_') {
                e += 1;
            }
            (e, &text[s..e])
        };
        let (e, kind) = word(i);
        if !matches!(kind, "query" | "mutation" | "subscription" | "fragment") {
            return out;
        }
        let (_, name) = word(e);
        // To the brace that closes the selection.
        let (mut depth, mut j, mut quote, mut opened) = (0i32, e, false, false);
        while j < b.len() {
            match b[j] {
                b'"' => quote = !quote,
                b'\\' if quote => j += 1,
                b'{' | b'(' if !quote => {
                    depth += 1;
                    opened |= b[j] == b'{' && depth == 1;
                }
                b'}' | b')' if !quote => {
                    depth -= 1;
                    if depth == 0 && b[j] == b'}' && opened {
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        if j >= b.len() || name.is_empty() {
            return out;
        }
        out.push(Def {
            kind: kind.into(),
            name: name.into(),
            text: text[i..=j].to_string(),
        });
        i = j + 1;
    }
    out
}

/// The fragments `text` spreads.
fn spreads(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = text[from..].find("...") {
        let at = from + i + 3;
        from = at;
        let rest = text[at..].trim_start();
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(rest.len());
        let name = &rest[..end];
        if !name.is_empty() && name != "on" {
            out.push(name);
        }
    }
    out
}

/// `($id: ID!, $n: Int = 5)` as name and type.
pub fn variables(text: &str) -> Vec<(String, String)> {
    let head = &text[..text.find('{').unwrap_or(text.len())];
    let Some(open) = head.find('(') else {
        return vec![];
    };
    // A default can hold a brace, so the head is found by its parentheses.
    let mut depth = 0;
    let mut end = text.len();
    for (i, c) in text[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end = open + i;
                    break;
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for part in text[open + 1..end].split('$').skip(1) {
        let Some((name, rest)) = part.split_once(':') else {
            continue;
        };
        let ty: String = rest
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || "_[]!".contains(*c))
            .collect();
        let mut ty = ty;
        if rest.contains('=') {
            ty = ty.trim_end_matches('!').to_string();
        }
        out.push((name.trim().to_string(), ty));
    }
    out
}

/// GraphQL's tokens: names, numbers, strings, `...`, and single marks.
fn tokens(text: &str) -> Vec<&str> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let s = i;
        match b[i] {
            c if c.is_ascii_whitespace() || c == b',' => {
                i += 1;
                continue;
            }
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'"' if text[i..].starts_with("\"\"\"") => {
                i = text[i + 3..].find("\"\"\"").map_or(b.len(), |j| i + j + 6);
            }
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(b.len());
            }
            b'.' if text[i..].starts_with("...") => i += 3,
            c if c.is_ascii_alphanumeric() || c == b'_' || c == b'-' => {
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b"_-+.".contains(&b[i])) {
                    i += 1;
                }
            }
            _ => {
                i += 1;
                while !text.is_char_boundary(i) {
                    i += 1;
                }
            }
        }
        out.extend(text.get(s..i));
    }
    out
}

/// Prints a document the way graphql-js does.  A server with a list of the
/// queries it takes may compare them to the letter.
struct Layout<'a> {
    t: Vec<&'a str>,
    i: usize,
    typed: bool,
}

/// Where graphql-js breaks a field's arguments over lines.
const WIDE: usize = 80;

impl<'a> Layout<'a> {
    fn peek(&self) -> &'a str {
        self.t.get(self.i).copied().unwrap_or("")
    }

    fn next(&mut self) -> &'a str {
        self.i += 1;
        self.t.get(self.i - 1).copied().unwrap_or("")
    }

    fn value(&mut self) -> String {
        match self.next() {
            "$" => format!("${}", self.next()),
            "[" => {
                let mut v = Vec::new();
                while !matches!(self.peek(), "]" | "") {
                    v.push(self.value());
                }
                self.next();
                format!("[{}]", v.join(", "))
            }
            "{" => {
                let mut v = Vec::new();
                while !matches!(self.peek(), "}" | "") {
                    v.push(self.pair());
                }
                self.next();
                format!("{{{}}}", v.join(", "))
            }
            t => t.to_string(),
        }
    }

    fn pair(&mut self) -> String {
        let k = self.next();
        self.next();
        format!("{k}: {}", self.value())
    }

    fn args(&mut self) -> Vec<String> {
        let mut v = Vec::new();
        if self.peek() == "(" {
            self.next();
            while !matches!(self.peek(), ")" | "") {
                v.push(self.pair());
            }
            self.next();
        }
        v
    }

    fn directives(&mut self) -> String {
        let mut out = String::new();
        while self.peek() == "@" {
            self.next();
            out.push_str(&format!(" @{}", self.next()));
            let a = self.args();
            if !a.is_empty() {
                out.push_str(&format!("({})", a.join(", ")));
            }
        }
        out
    }

    fn selection(&mut self, pad: &str, typed: bool) -> String {
        if self.peek() != "{" {
            return String::new();
        }
        self.next();
        let inner = format!("{pad}  ");
        let mut out = String::from("{\n");
        let mut has = false;
        while !matches!(self.peek(), "}" | "") {
            let mut line = String::new();
            let first = self.next();
            let mut on = false;
            if first == "..." {
                line.push_str("...");
                if self.peek() == "on" {
                    self.next();
                    line.push_str(&format!(" on {}", self.next()));
                } else if !matches!(self.peek(), "{" | "@") {
                    line.push_str(self.next());
                }
                on = true;
            } else {
                line.push_str(first);
                has |= first.starts_with("__");
                if self.peek() == ":" {
                    self.next();
                    line.push_str(&format!(": {}", self.next()));
                }
            }
            let a = if on { vec![] } else { self.args() };
            if !a.is_empty() {
                let flat = format!("{line}({})", a.join(", "));
                line = if flat.len() > WIDE {
                    format!(
                        "{line}(\n{inner}  {}\n{inner})",
                        a.join(&format!("\n{inner}  "))
                    )
                } else {
                    flat
                };
            }
            line.push_str(&self.directives());
            let sub = self.selection(&inner, self.typed);
            if !sub.is_empty() {
                line.push_str(&format!(" {sub}"));
            }
            out.push_str(&format!("{inner}{line}\n"));
        }
        self.next();
        if typed && !has {
            out.push_str(&format!("{inner}__typename\n"));
        }
        out + pad + "}"
    }

    fn definition(&mut self) -> String {
        let kind = self.next();
        let mut head = format!("{kind} {}", self.next());
        if self.peek() == "on" {
            self.next();
            head.push_str(&format!(" on {}", self.next()));
        }
        if self.peek() == "(" {
            self.next();
            let mut vars = Vec::new();
            while !matches!(self.peek(), ")" | "") {
                self.next();
                let mut v = format!("${}: ", self.next());
                self.next();
                while !matches!(self.peek(), "$" | ")" | "=" | "@" | "") {
                    v.push_str(self.next());
                }
                if self.peek() == "=" {
                    self.next();
                    v.push_str(&format!(" = {}", self.value()));
                }
                v.push_str(&self.directives());
                vars.push(v);
            }
            self.next();
            head.push_str(&format!("({})", vars.join(", ")));
        }
        head.push_str(&self.directives());
        let body = self.selection("", self.typed && kind == "fragment");
        format!("{head} {body}")
    }
}

/// `text` laid out as graphql-js prints it; `typed` adds `__typename` to every
/// selection but the operation's own, as Apollo's client does.
pub fn print(text: &str, typed: bool) -> String {
    if text.starts_with("#persisted") {
        return text.into();
    }
    let mut l = Layout {
        t: tokens(text),
        i: 0,
        typed,
    };
    let mut out = Vec::new();
    while l.i < l.t.len() {
        out.push(l.definition());
    }
    out.join("\n\n")
}

struct Printer<'w> {
    w: &'w World,
}

impl Printer<'_> {
    fn s(&self, v: &Val, path: &[&str]) -> Option<String> {
        self.w.refuel();
        let mut v = v.clone();
        for k in path {
            v = self.w.get(&v, k, 0);
        }
        v.text()
    }

    fn list(&self, v: &Val, k: &str) -> Vec<Val> {
        let mut out = Vec::new();
        self.w.refuel();
        for v in self.w.get(v, k, 0).ways() {
            if let Val::Array(n, env) = &v
                && let Kind::Array(items) = self.w.p.kind(*n)
            {
                for i in items.iter() {
                    out.push(self.w.ask(*i, env));
                }
            }
        }
        out
    }

    fn ty(&self, v: &Val) -> String {
        match self.s(v, &["kind"]).as_deref() {
            Some("NonNullType") => format!("{}!", self.ty(&self.w.get(v, "type", 0))),
            Some("ListType") => format!("[{}]", self.ty(&self.w.get(v, "type", 0))),
            _ => self.s(v, &["name", "value"]).unwrap_or_default(),
        }
    }

    fn value(&self, v: &Val) -> String {
        match self.s(v, &["kind"]).as_deref() {
            Some("Variable") => format!("${}", self.s(v, &["name", "value"]).unwrap_or_default()),
            Some("StringValue") => {
                format!("{:?}", self.s(v, &["value"]).unwrap_or_default())
            }
            Some("NullValue") => "null".into(),
            Some("BooleanValue") => match self.w.get(v, "value", 0) {
                Val::Bool(b) => b.to_string(),
                _ => "true".into(),
            },
            Some("ListValue") => format!(
                "[{}]",
                self.list(v, "values")
                    .iter()
                    .map(|v| self.value(v))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Some("ObjectValue") => format!(
                "{{{}}}",
                self.list(v, "fields")
                    .iter()
                    .map(|f| format!(
                        "{}: {}",
                        self.s(f, &["name", "value"]).unwrap_or_default(),
                        self.value(&self.w.get(f, "value", 0))
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            _ => self.s(v, &["value"]).unwrap_or_default(),
        }
    }

    fn args(&self, v: &Val) -> String {
        let a: Vec<String> = self
            .list(v, "arguments")
            .iter()
            .map(|a| {
                format!(
                    "{}: {}",
                    self.s(a, &["name", "value"]).unwrap_or_default(),
                    self.value(&self.w.get(a, "value", 0))
                )
            })
            .collect();
        if a.is_empty() {
            String::new()
        } else {
            format!("({})", a.join(", "))
        }
    }

    fn directives(&self, v: &Val) -> String {
        self.list(v, "directives")
            .iter()
            .map(|d| {
                format!(
                    " @{}{}",
                    self.s(d, &["name", "value"]).unwrap_or_default(),
                    self.args(d)
                )
            })
            .collect()
    }

    fn selection(&self, v: &Val, depth: usize) -> String {
        self.w.refuel();
        let set = self.w.get(v, "selectionSet", 0);
        let items = self.list(&set, "selections");
        if items.is_empty() || depth > 40 {
            return String::new();
        }
        let pad = "  ".repeat(depth + 1);
        let mut out = String::from(" {\n");
        for s in items {
            let name = self.s(&s, &["name", "value"]).unwrap_or_default();
            let line = match self.s(&s, &["kind"]).as_deref() {
                Some("FragmentSpread") => format!("...{name}{}", self.directives(&s)),
                Some("InlineFragment") => {
                    let on = self.s(&s, &["typeCondition", "name", "value"]);
                    let on = on.map_or(String::new(), |t| format!(" on {t}"));
                    format!(
                        "...{on}{}{}",
                        self.directives(&s),
                        self.selection(&s, depth + 1)
                    )
                }
                _ => {
                    let alias = self.s(&s, &["alias", "value"]);
                    let alias = alias.map_or(String::new(), |a| format!("{a}: "));
                    format!(
                        "{alias}{name}{}{}{}",
                        self.args(&s),
                        self.directives(&s),
                        self.selection(&s, depth + 1)
                    )
                }
            };
            out.push_str(&format!("{pad}{line}\n"));
        }
        out + &"  ".repeat(depth) + "}"
    }

    /// One definition of a parsed document, as text again.
    fn def(&self, d: &Val) -> Option<Def> {
        let name = self.s(d, &["name", "value"])?;
        match self.s(d, &["kind"])?.as_str() {
            "FragmentDefinition" => {
                let on = self.s(d, &["typeCondition", "name", "value"])?;
                let text = format!("fragment {name} on {on}{}", self.selection(d, 0));
                Some(Def {
                    kind: "fragment".into(),
                    name,
                    text,
                })
            }
            "OperationDefinition" => {
                let kind = self.s(d, &["operation"])?;
                let vars: Vec<String> = self
                    .list(d, "variableDefinitions")
                    .iter()
                    .map(|v| {
                        let default = self.w.get(v, "defaultValue", 0);
                        let default = match default {
                            Val::Object(..) => format!(" = {}", self.value(&default)),
                            _ => String::new(),
                        };
                        format!(
                            "${}: {}{default}",
                            self.s(v, &["variable", "name", "value"])
                                .unwrap_or_default(),
                            self.ty(&self.w.get(v, "type", 0))
                        )
                    })
                    .collect();
                let vars = if vars.is_empty() {
                    String::new()
                } else {
                    format!("({})", vars.join(", "))
                };
                let text = format!(
                    "{kind} {name}{vars}{}{}",
                    self.directives(d),
                    self.selection(d, 0)
                );
                Some(Def { kind, name, text })
            }
            _ => None,
        }
    }
}

fn starts(s: &str) -> bool {
    let mut t = s.trim_start();
    while let Some(r) = t.strip_prefix('#') {
        t = r.split_once('\n').map_or("", |x| x.1).trim_start();
    }
    ["query", "mutation", "subscription", "fragment"]
        .iter()
        .any(|k| {
            t.strip_prefix(k)
                .is_some_and(|r| r.starts_with([' ', '\n', '\t', '(']))
        })
}

/// An operation the server keeps the text of: a hash with its kind and name
/// beside it, as arguments or as an object's values.
fn persisted(w: &World, nodes: &[Node]) -> Option<Def> {
    let text = |n: &Node| match w.p.kind(*n) {
        Kind::Str(s) => Some(s.to_string()),
        _ => None,
    };
    let all: Vec<String> = nodes.iter().filter_map(text).collect();
    let hash = all
        .iter()
        .find(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let kind = all
        .iter()
        .find(|s| matches!(s.as_str(), "query" | "mutation"))?;
    let name = all.iter().find(|s| {
        *s != kind
            && *s != hash
            && s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })?;
    Some(Def {
        kind: kind.clone(),
        name: name.clone(),
        text: format!("#persisted {hash}"),
    })
}

pub fn find(w: &World) -> Vec<Op> {
    let mut ops: BTreeMap<String, (Def, Node)> = BTreeMap::new();
    let mut frags: BTreeMap<String, String> = BTreeMap::new();
    let mut take = |d: Def, n: Node| {
        if d.kind == "fragment" {
            let e = frags.entry(d.name).or_default();
            if d.text.len() > e.len() {
                *e = d.text;
            }
        } else {
            let old = ops.get(&d.name).map_or(0, |o| o.0.text.len());
            if d.text.len() > old {
                ops.insert(d.name.clone(), (d, n));
            }
        }
    };
    for n in 0..w.p.nodes.len() as u32 {
        match w.p.kind(n) {
            Kind::Str(s) if s.len() > 12 && starts(s) => {
                for d in defs(s) {
                    take(d, n);
                }
            }
            Kind::Concat(parts) | Kind::Tagged(_, parts) => {
                let first = parts.iter().find_map(|p| match w.p.kind(*p) {
                    Kind::Str(s) if !s.trim().is_empty() => Some(s),
                    _ => None,
                });
                // A template may open with the fragments it uses.
                if !first.is_some_and(|s| starts(s)) {
                    continue;
                }
                let vals: Vec<Val> = parts.iter().map(|p| w.ask(*p, &None)).collect();
                if let Val::Str(p) = w.concat(&vals) {
                    let text: String = p
                        .iter()
                        .map(|p| match p {
                            Part::Lit(s) => s.as_str(),
                            _ => "",
                        })
                        .collect();
                    for d in defs(&text) {
                        take(d, n);
                    }
                }
            }
            Kind::New(_, args) | Kind::Call(_, args) if args.len() > 2 => {
                if let Some(d) = persisted(w, args) {
                    take(d, n);
                }
            }
            _ => {}
        }
    }
    let pr = Printer { w };
    for (n, _) in &w.p.objects {
        let Kind::Object(props) = w.p.kind(*n) else {
            continue;
        };
        let values: Vec<Node> = props.iter().map(|p| p.value).collect();
        if let Some(d) = persisted(w, &values) {
            take(d, *n);
        }
        let says = |k: &str, v: &str| {
            props.iter().any(|p| {
                matches!(&p.key, crate::ir::Key::Name(x) if &**x == k)
                    && matches!(w.p.kind(p.value), Kind::Str(s) if &**s == v)
            })
        };
        if says("kind", "OperationDefinition") || says("kind", "FragmentDefinition") {
            w.refuel();
            let v = Val::Object(*n, None);
            if let Some(d) = pr.def(&v) {
                take(d, *n);
            }
        }
        // Relay keeps the text with its name, or an id where the text stays
        // on the server.
        if says("operationKind", "query") || says("operationKind", "mutation") {
            let v = Val::Object(*n, None);
            let kind = pr.s(&v, &["operationKind"]).unwrap_or_default();
            if let (Some(name), Some(id)) = (pr.s(&v, &["name"]), pr.s(&v, &["id"]))
                && pr.s(&v, &["text"]).is_none()
            {
                take(
                    Def {
                        kind,
                        name,
                        text: format!("#persisted {id}"),
                    },
                    *n,
                );
            }
        }
    }
    ops.into_values()
        .map(|(d, n)| {
            let mut text = d.text.clone();
            let mut have: BTreeSet<String> = BTreeSet::new();
            let mut todo: VecDeque<String> = spreads(&text).into_iter().map(String::from).collect();
            let mut missing = Vec::new();
            while let Some(f) = todo.pop_front() {
                if !have.insert(f.clone()) {
                    continue;
                }
                match frags.get(&f) {
                    Some(t) => {
                        todo.extend(spreads(t).into_iter().map(String::from));
                        text.push_str("\n\n");
                        text.push_str(t);
                    }
                    None => missing.push(f),
                }
            }
            let at = w.p.at[n as usize];
            Op {
                protocol: Protocol::GraphQl,
                method: d.kind,
                name: d.name,
                vars: variables(&d.text),
                missing,
                doc: text,
                file: w.p.files[at.0 as usize].url.clone(),
                at: at.1,
                sure: 3,
                seen: 1,
                ..Op::default()
            }
        })
        .collect()
}

/// What to ask a server for its whole schema.
pub const ASK: &str = "query IntrospectionQuery { __schema { queryType { name } mutationType { name } types { kind name fields(includeDeprecated: false) { name description args { name type { ...T } } type { ...T } } } } } fragment T on __Type { kind name ofType { kind name ofType { kind name ofType { kind name ofType { kind name } } } } }";

/// A type as GraphQL writes it, and the name inside.
fn written(t: &serde_json::Value) -> (String, String) {
    let inner = || written(&t["ofType"]);
    match t["kind"].as_str() {
        Some("NON_NULL") => {
            let (w, n) = inner();
            (format!("{w}!"), n)
        }
        Some("LIST") => {
            let (w, n) = inner();
            (format!("[{w}]"), n)
        }
        _ => {
            let n = t["name"].as_str().unwrap_or("String").to_string();
            (n.clone(), n)
        }
    }
}

/// How deep a made-up selection goes, and how many fields at each level.
const DEEP: usize = 3;
const FIELDS: usize = 30;

fn pick(types: &BTreeMap<&str, &serde_json::Value>, name: &str, deep: usize) -> Option<String> {
    let t = types.get(name)?;
    match t["kind"].as_str()? {
        "SCALAR" | "ENUM" => return Some(String::new()),
        "UNION" => return Some("{ __typename }".into()),
        _ => {}
    }
    let mut out = Vec::new();
    for f in t["fields"].as_array()? {
        let needs = f["args"]
            .as_array()
            .is_some_and(|a| a.iter().any(|a| a["type"]["kind"] == "NON_NULL"));
        if needs || out.len() >= FIELDS {
            continue;
        }
        let name = f["name"].as_str()?;
        match pick(types, &written(&f["type"]).1, deep.saturating_sub(1)) {
            Some(s) if s.is_empty() => out.push(name.to_string()),
            Some(s) if deep > 1 => out.push(format!("{name} {s}")),
            _ => {}
        }
    }
    if out.is_empty() {
        out.push("__typename".into());
    }
    Some(format!("{{ {} }}", out.join(" ")))
}

/// An operation for every query and mutation a server's schema lists, from
/// the `data` of its answer to [`ASK`].
pub fn from_schema(data: &serde_json::Value) -> Vec<Op> {
    let schema = &data["__schema"];
    let types: BTreeMap<&str, &serde_json::Value> = schema["types"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| Some((t["name"].as_str()?, t)))
        .collect();
    let mut out = Vec::new();
    for (kind, root) in [("query", "queryType"), ("mutation", "mutationType")] {
        let Some(root) = schema[root]["name"].as_str().and_then(|n| types.get(n)) else {
            continue;
        };
        for f in root["fields"].as_array().into_iter().flatten() {
            let Some(name) = f["name"].as_str() else {
                continue;
            };
            let vars: Vec<(String, String)> = f["args"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| Some((a["name"].as_str()?.to_string(), written(&a["type"]).0)))
                .collect();
            let list = |each: &dyn Fn(&(String, String)) -> String| match vars.is_empty() {
                true => String::new(),
                false => format!("({})", vars.iter().map(each).collect::<Vec<_>>().join(", ")),
            };
            let heads = list(&|(n, t)| format!("${n}: {t}"));
            let args = list(&|(n, _)| format!("{n}: ${n}"));
            let body = pick(&types, &written(&f["type"]).1, DEEP).unwrap_or_default();
            out.push(Op {
                protocol: Protocol::GraphQl,
                method: kind.into(),
                name: name.into(),
                doc: print(
                    &format!("{kind} {name}{heads} {{ {name}{args} {body} }}"),
                    false,
                ),
                vars,
                sure: 3,
                seen: 1,
                ..Op::default()
            });
        }
    }
    out
}
