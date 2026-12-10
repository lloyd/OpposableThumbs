//! JavaScript made small enough to reason about: every expression of every
//! file in one arena, with names resolved to symbols and symbols to what
//! they were given.  The parser's own tree borrows from the source and has
//! a couple hundred kinds of node; this has the few that say what a string,
//! an object or a function is.

use std::collections::HashMap;

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::SourceType;
use oxc_syntax::scope::ScopeFlags;

pub type Node = u32;
pub type Sym = u32;
pub type Func = u32;
pub type Klass = u32;

#[derive(Debug, Clone)]
pub enum Key {
    Name(Box<str>),
    Computed(Node),
    /// `...value`
    Spread,
}

#[derive(Debug, Clone)]
pub struct Prop {
    pub key: Key,
    pub value: Node,
    pub getter: bool,
}

#[derive(Debug, Clone)]
pub enum Kind {
    Str(Box<str>),
    Num(f64),
    Bool(bool),
    Null,
    /// A template or a chain of `+`: its parts in order.
    Concat(Box<[Node]>),
    Id(Sym),
    Global(Box<str>),
    This,
    Super,
    Member(Node, Box<str>),
    Index(Node, Node),
    Call(Node, Box<[Node]>),
    New(Node, Box<[Node]>),
    Import(Node),
    Object(Box<[Prop]>),
    Array(Box<[Node]>),
    Function(Func),
    Class(Klass),
    /// Any one of these: `a ? b : c`, `a || b`.
    Either(Box<[Node]>),
    Assign(Node, Node),
    Spread(Node),
    Tagged(Node, Box<[Node]>),
    /// A function's parameter, where a pattern takes it apart.
    Param(Func, u32),
    /// Parameter `.1` and every one after it.
    Rest(Func, u32),
    /// What file `.0` imports: from `.1`, the export `.2` (`*` for all).
    Imported(u32, Box<str>, Box<str>),
    Other,
}

#[derive(Debug, Default, Clone)]
pub struct Function_ {
    pub params: u32,
    pub returns: Vec<Node>,
    pub parent: Option<Func>,
    pub class: Option<Klass>,
    /// The name it is a method or property by, or declared with.
    pub name: Option<Box<str>>,
    pub node: Node,
    /// One past the last node inside it.
    pub end: Node,
    pub arrow: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Class_ {
    pub parent: Option<Node>,
    pub members: Vec<(Box<str>, Node, bool)>,
    pub constructor: Option<Func>,
    pub name: Option<Box<str>>,
}

/// `target.key = value`, in a function or at the top of a file.
#[derive(Debug, Clone)]
pub struct Store {
    pub target: Node,
    pub key: Box<str>,
    pub value: Node,
    pub func: Option<Func>,
}

#[derive(Debug, Default)]
pub struct File {
    pub url: String,
    /// Export name to what it is.
    pub exports: HashMap<Box<str>, Node>,
    /// `export * from`
    pub all_from: Vec<Box<str>>,
    pub errors: usize,
}

#[derive(Default)]
pub struct Program_ {
    pub nodes: Vec<Kind>,
    /// Where each node starts in its file, and which file.
    pub at: Vec<(u32, u32)>,
    /// What each symbol was given, in order.
    pub syms: Vec<Vec<Node>>,
    pub sym_names: Vec<Box<str>>,
    pub funcs: Vec<Function_>,
    pub classes: Vec<Class_>,
    pub files: Vec<File>,
    /// Every call, and the function it's in.
    pub calls: Vec<(Node, Option<Func>)>,
    pub objects: Vec<(Node, Option<Func>)>,
    pub stores: Vec<Store>,
    /// The function each `this`, object or call sits in, where it matters.
    pub owner: HashMap<Node, Func>,
}

impl Program_ {
    pub fn kind(&self, n: Node) -> &Kind {
        &self.nodes[n as usize]
    }

    /// Adds a file's code.  False when it isn't JavaScript.
    pub fn add(&mut self, url: &str, code: &str) -> bool {
        let file = self.files.len() as u32;
        // A module's `import` fails to parse as a script, and a script's
        // sloppiness as a module, so each gets its try.
        for (i, ty) in [SourceType::mjs(), SourceType::cjs(), SourceType::tsx()]
            .into_iter()
            .enumerate()
        {
            let alloc = Allocator::default();
            let ret = Parser::new(&alloc, code, ty).parse();
            if ret.fatal_error && i < 2 {
                continue;
            }
            if ret.fatal_error {
                return false;
            }
            let errors = ret.diagnostics.len();
            let program = alloc.alloc(ret.program);
            let sem = SemanticBuilder::new()
                .with_build_nodes(false)
                .build(program);
            let scoping = sem.semantic.into_scoping();
            let base = self.syms.len() as u32;
            for name in scoping.symbol_names() {
                self.syms.push(Vec::new());
                self.sym_names.push(name.into());
            }
            self.files.push(File {
                url: url.into(),
                errors,
                ..File::default()
            });
            let mut l = Lower {
                p: self,
                scoping: &scoping,
                base,
                file,
                funcs: Vec::new(),
                class: Vec::new(),
                name: None,
            };
            l.visit_program(program);
            return true;
        }
        false
    }
}

struct Lower<'p, 's> {
    p: &'p mut Program_,
    scoping: &'s Scoping,
    base: u32,
    file: u32,
    funcs: Vec<Func>,
    class: Vec<(Klass, usize)>,
    /// What the next function or class is called, from where it's put.
    name: Option<Box<str>>,
}

impl<'p, 's> Lower<'p, 's> {
    fn node(&mut self, k: Kind, at: u32) -> Node {
        let n = self.p.nodes.len() as u32;
        self.p.nodes.push(k);
        self.p.at.push((self.file, at));
        n
    }

    fn func(&self) -> Option<Func> {
        self.funcs.last().copied()
    }

    /// The function `this` belongs to here.
    fn this(&self) -> Option<Func> {
        // A field's own arrow is the class's, whatever function that's in.
        let from = self.class.last().map_or(0, |c| c.1);
        let inside = self.funcs.get(from..).unwrap_or(&[]);
        let plain = |f: &&Func| !self.p.funcs[**f as usize].arrow;
        match inside.iter().rev().find(plain) {
            Some(f) => Some(*f),
            None if from > 0 || !self.class.is_empty() => inside.first().copied(),
            None => None,
        }
    }

    fn sym(&mut self, id: &BindingIdentifier) -> Option<Sym> {
        id.symbol_id.get().map(|s| self.base + s.index() as u32)
    }

    fn reference(&mut self, id: &IdentifierReference) -> Node {
        let sym = id
            .reference_id
            .get()
            .and_then(|r| self.scoping.get_reference(r).symbol_id())
            .map(|s| self.base + s.index() as u32);
        let k = match sym {
            Some(s) => Kind::Id(s),
            None => Kind::Global(id.name.as_str().into()),
        };
        self.node(k, id.span.start)
    }

    /// Gives what `pat` names from `value`.
    fn bind(&mut self, pat: &BindingPattern<'_>, value: Node) {
        match pat {
            BindingPattern::BindingIdentifier(id) => {
                if let Some(s) = self.sym(id) {
                    self.p.syms[s as usize].push(value);
                }
            }
            BindingPattern::ObjectPattern(o) => {
                for prop in &o.properties {
                    let at = prop.span.start;
                    let n = match key_name(&prop.key) {
                        Some(k) => self.node(Kind::Member(value, k), at),
                        None => self.node(Kind::Other, at),
                    };
                    self.bind(&prop.value, n);
                }
                if let Some(r) = &o.rest {
                    self.bind(&r.argument, value);
                }
            }
            BindingPattern::ArrayPattern(a) => {
                for (i, el) in a.elements.iter().enumerate() {
                    if let Some(p) = el.as_binding_pattern() {
                        let idx = self.node(Kind::Num(i as f64), a.span.start);
                        let n = self.node(Kind::Index(value, idx), a.span.start);
                        self.bind(p, n);
                    }
                }
            }
            BindingPattern::AssignmentPattern(a) => {
                let d = self.expr(&a.right);
                let n = self.node(Kind::Either(Box::new([value, d])), a.span.start);
                self.bind(&a.left, n);
            }
        }
    }

    fn params(&mut self, f: Func, params: &FormalParameters<'_>) {
        for (i, p) in params.items.iter().enumerate() {
            let at = p.span.start;
            let mut n = self.node(Kind::Param(f, i as u32), at);
            if let Some(d) = &p.initializer {
                let d = self.expr(d);
                n = self.node(Kind::Either(Box::new([n, d])), at);
            }
            self.bind(&p.pattern, n);
        }
        self.p.funcs[f as usize].params = params.items.len() as u32;
        if let Some(r) = &params.rest {
            let i = params.items.len() as u32;
            let n = self.node(Kind::Rest(f, i), params.span.start);
            self.bind(&r.rest.argument, n);
        }
    }

    fn open(&mut self, at: u32, arrow: bool) -> (Func, Node) {
        let f = self.p.funcs.len() as u32;
        let node = self.node(Kind::Function(f), at);
        let name = self.name.take();
        let depth = self.funcs.len();
        let class = match self.class.last() {
            Some((c, d)) if *d == depth || arrow => Some(*c),
            _ if arrow => self.func().and_then(|f| self.p.funcs[f as usize].class),
            _ => None,
        };
        self.p.funcs.push(Function_ {
            parent: self.func(),
            class,
            name,
            node,
            arrow,
            ..Function_::default()
        });
        self.funcs.push(f);
        (f, node)
    }

    fn close(&mut self, f: Func) {
        self.funcs.pop();
        self.p.funcs[f as usize].end = self.p.nodes.len() as u32;
    }

    fn function(&mut self, it: &Function<'_>) -> Node {
        let (f, node) = self.open(it.span.start, false);
        if let Some(id) = &it.id {
            if self.p.funcs[f as usize].name.is_none() {
                self.p.funcs[f as usize].name = Some(id.name.as_str().into());
            }
            if let Some(s) = self.sym(id) {
                self.p.syms[s as usize].push(node);
            }
        }
        self.params(f, &it.params);
        if let Some(b) = &it.body {
            for s in &b.statements {
                self.statement(s);
            }
        }
        self.close(f);
        node
    }

    fn statement(&mut self, s: &Statement<'_>) {
        self.visit_statement(s);
    }

    fn arrow(&mut self, it: &ArrowFunctionExpression<'_>) -> Node {
        let (f, node) = self.open(it.span.start, true);
        self.params(f, &it.params);
        match &it.body {
            ArrowFunctionBody::FunctionBody(b) => {
                for s in &b.statements {
                    self.statement(s);
                }
            }
            b => {
                if let Some(e) = b.as_expression() {
                    let n = self.expr(e);
                    self.p.funcs[f as usize].returns.push(n);
                }
            }
        }
        self.close(f);
        node
    }

    fn class(&mut self, it: &Class<'_>) -> Node {
        let c = self.p.classes.len() as u32;
        let node = self.node(Kind::Class(c), it.span.start);
        let name = self
            .name
            .take()
            .or_else(|| it.id.as_ref().map(|i| i.name.as_str().into()));
        let parent = it.heritage.as_ref().map(|h| self.expr(&h.expression));
        self.p.classes.push(Class_ {
            parent,
            name,
            ..Class_::default()
        });
        if let Some(id) = &it.id
            && let Some(s) = self.sym(id)
        {
            self.p.syms[s as usize].push(node);
        }
        self.class.push((c, self.funcs.len()));
        for el in &it.body.body {
            match el {
                ClassElement::MethodDefinition(m) => {
                    let key = key_name(&m.key);
                    self.name = key.clone();
                    let n = self.function(&m.value);
                    if m.kind == MethodDefinitionKind::Constructor {
                        if let Kind::Function(f) = self.p.nodes[n as usize] {
                            self.p.classes[c as usize].constructor = Some(f);
                        }
                    } else if let Some(k) = key {
                        let getter = m.kind == MethodDefinitionKind::Get;
                        self.p.classes[c as usize].members.push((k, n, getter));
                    }
                }
                ClassElement::PropertyDefinition(p) => {
                    if let Some(v) = &p.value {
                        let key = key_name(&p.key);
                        self.name = key.clone();
                        let n = self.expr(v);
                        self.name = None;
                        if let Some(k) = key {
                            self.p.classes[c as usize].members.push((k, n, false));
                        }
                    }
                }
                ClassElement::StaticBlock(b) => {
                    for s in &b.body {
                        self.statement(s);
                    }
                }
                _ => {}
            }
        }
        self.class.pop();
        node
    }

    fn args(&mut self, args: &[Argument<'_>]) -> Box<[Node]> {
        args.iter()
            .map(|a| match a {
                Argument::SpreadElement(s) => {
                    let n = self.expr(&s.argument);
                    self.node(Kind::Spread(n), s.span.start)
                }
                a => match a.as_expression() {
                    Some(e) => self.expr(e),
                    None => self.node(Kind::Other, 0),
                },
            })
            .collect()
    }

    fn template(&mut self, t: &TemplateLiteral<'_>) -> Vec<Node> {
        let mut parts = Vec::new();
        for (i, q) in t.quasis.iter().enumerate() {
            let text = q
                .value
                .cooked
                .as_ref()
                .map_or_else(|| q.value.raw.to_string(), |c| c.display().to_string());
            if !text.is_empty() {
                parts.push(self.node(Kind::Str(text.into()), q.span.start));
            }
            if let Some(e) = t.expressions.get(i) {
                parts.push(self.expr(e));
            }
        }
        parts
    }

    fn plus(&mut self, e: &BinaryExpression<'_>, out: &mut Vec<Node>) {
        match &e.left {
            Expression::BinaryExpression(b) if b.operator == BinaryOperator::Addition => {
                self.plus(b, out)
            }
            l => out.push(self.expr(l)),
        }
        out.push(self.expr(&e.right));
    }

    fn object(&mut self, o: &ObjectExpression<'_>) -> Node {
        let mut props = Vec::new();
        for p in &o.properties {
            match p {
                ObjectPropertyKind::SpreadProperty(s) => {
                    let value = self.expr(&s.argument);
                    props.push(Prop {
                        key: Key::Spread,
                        value,
                        getter: false,
                    });
                }
                ObjectPropertyKind::ObjectProperty(p) => {
                    let key = match key_name(&p.key) {
                        Some(k) => Key::Name(k),
                        None => match p.key.as_expression() {
                            Some(e) => Key::Computed(self.expr(e)),
                            None => continue,
                        },
                    };
                    if let Key::Name(k) = &key {
                        self.name = Some(k.clone());
                    }
                    let value = self.expr(&p.value);
                    self.name = None;
                    props.push(Prop {
                        key,
                        value,
                        getter: false,
                    });
                }
                ObjectPropertyKind::MethodProperty(m) => {
                    let key = match key_name(&m.key) {
                        Some(k) => k,
                        None => continue,
                    };
                    self.name = Some(key.clone());
                    let value = self.function(&m.value);
                    props.push(Prop {
                        key: Key::Name(key),
                        value,
                        getter: m.kind == ObjectMethodKind::Get,
                    });
                }
            }
        }
        let n = self.node(Kind::Object(props.into()), o.span.start);
        self.p.objects.push((n, self.funcs.last().copied()));
        n
    }

    fn call(&mut self, c: &CallExpression<'_>) -> Node {
        self.name = None;
        let callee = self.expr(&c.callee);
        let args = self.args(&c.arguments);
        // An async function compiled to a state machine returns by calling it.
        if let (Kind::Member(_, m), [how, what]) = (&self.p.nodes[callee as usize], &*args)
            && let Some(f) = self.funcs.last()
            && match (&**m, &self.p.nodes[*how as usize]) {
                ("abrupt", Kind::Str(s)) => &**s == "return",
                ("a", Kind::Num(n)) => *n == 2.0,
                _ => false,
            }
        {
            self.p.funcs[*f as usize].returns.push(*what);
        }
        let n = self.node(Kind::Call(callee, args), c.span.start);
        self.p.calls.push((n, self.funcs.last().copied()));
        n
    }

    fn member(&mut self, m: &MemberExpression<'_>) -> Node {
        match m {
            MemberExpression::StaticMemberExpression(m) => {
                let o = self.expr(&m.object);
                self.node(
                    Kind::Member(o, m.property.name.as_str().into()),
                    m.property.span.start,
                )
            }
            MemberExpression::ComputedMemberExpression(m) => {
                let o = self.expr(&m.object);
                if let Expression::StringLiteral(s) = &m.expression {
                    let k = text(s);
                    return self.node(Kind::Member(o, k.into()), m.span.start);
                }
                let i = self.expr(&m.expression);
                self.node(Kind::Index(o, i), m.span.start)
            }
            MemberExpression::PrivateFieldExpression(m) => {
                let o = self.expr(&m.object);
                self.node(
                    Kind::Member(o, format!("#{}", m.field.name.as_str()).into()),
                    m.span.start,
                )
            }
        }
    }

    fn assign(&mut self, a: &AssignmentExpression<'_>) -> Node {
        // `x.y = function` names the function y.
        let key = match &a.left {
            AssignmentTarget::StaticMemberExpression(m) => {
                Some(Box::<str>::from(m.property.name.as_str()))
            }
            AssignmentTarget::ComputedMemberExpression(m) => match &m.expression {
                Expression::StringLiteral(s) => Some(text(s).into()),
                _ => None,
            },
            AssignmentTarget::PrivateFieldExpression(m) => {
                Some(format!("#{}", m.field.name.as_str()).into())
            }
            _ => None,
        };
        let target = match &a.left {
            AssignmentTarget::AssignmentTargetIdentifier(id) => Some(self.reference(id)),
            t => t.as_member_expression().map(|m| self.member(m)),
        };
        self.name = key.clone();
        let value = self.expr(&a.right);
        self.name = None;
        let at = a.span.start;
        match target.map(|t| (t, self.p.nodes[t as usize].clone())) {
            Some((_, Kind::Id(s))) => self.p.syms[s as usize].push(value),
            Some((_, Kind::Member(o, k))) => {
                let func = self.this();
                self.p.stores.push(Store {
                    target: o,
                    key: k,
                    value,
                    func,
                });
            }
            _ => {}
        }
        match target {
            Some(t) => self.node(Kind::Assign(t, value), at),
            None => value,
        }
    }

    fn either(&mut self, all: &[&Expression<'_>], at: u32) -> Node {
        let v: Vec<Node> = all.iter().map(|e| self.expr(e)).collect();
        self.node(Kind::Either(v.into()), at)
    }

    fn expr(&mut self, e: &Expression<'_>) -> Node {
        use Expression as E;
        let name = self.name.take();
        match e {
            E::StringLiteral(s) => {
                let t = text(s);
                self.node(Kind::Str(t.into()), s.span.start)
            }
            E::TemplateLiteral(t) => {
                let parts = self.template(t);
                self.node(Kind::Concat(parts.into()), t.span.start)
            }
            E::NumericLiteral(n) => self.node(Kind::Num(n.value), n.span.start),
            E::BooleanLiteral(b) => self.node(Kind::Bool(b.value), b.span.start),
            E::NullLiteral(n) => self.node(Kind::Null, n.span.start),
            E::Identifier(id) => self.reference(id),
            E::ThisExpression(t) => {
                let n = self.node(Kind::This, t.span.start);
                if let Some(f) = self.this() {
                    self.p.owner.insert(n, f);
                }
                n
            }
            E::Super(s) => {
                let n = self.node(Kind::Super, s.span.start);
                if let Some(f) = self.this() {
                    self.p.owner.insert(n, f);
                }
                n
            }
            E::ParenthesizedExpression(p) => {
                self.name = name;
                self.expr(&p.expression)
            }
            E::AwaitExpression(a) => self.expr(&a.argument),
            E::YieldExpression(y) => match &y.argument {
                Some(a) => self.expr(a),
                None => self.node(Kind::Other, y.span.start),
            },
            E::TSAsExpression(a) => self.expr(&a.expression),
            E::TSSatisfiesExpression(a) => self.expr(&a.expression),
            E::TSNonNullExpression(a) => self.expr(&a.expression),
            E::SequenceExpression(s) => {
                let mut last = 0;
                for e in &s.expressions {
                    last = self.expr(e);
                }
                last
            }
            E::ArrayExpression(a) => {
                let mut v = Vec::new();
                for el in &a.elements {
                    v.push(match el {
                        ArrayExpressionElement::SpreadElement(s) => {
                            let n = self.expr(&s.argument);
                            self.node(Kind::Spread(n), s.span.start)
                        }
                        el => match el.as_expression() {
                            Some(e) => self.expr(e),
                            None => self.node(Kind::Other, a.span.start),
                        },
                    });
                }
                self.node(Kind::Array(v.into()), a.span.start)
            }
            E::ArrowFunctionExpression(f) => {
                self.name = name;
                self.arrow(f)
            }
            E::FunctionExpression(f) => {
                self.name = name;
                self.function(f)
            }
            E::ClassExpression(c) => {
                self.name = name;
                self.class(c)
            }
            E::ObjectExpression(o) => self.object(o),
            E::CallExpression(c) => self.call(c),
            E::NewExpression(c) => {
                let callee = self.expr(&c.callee);
                let args = self.args(&c.arguments);
                let n = self.node(Kind::New(callee, args), c.span.start);
                self.p.calls.push((n, self.funcs.last().copied()));
                n
            }
            E::ImportExpression(i) => {
                let s = self.expr(&i.source);
                self.node(Kind::Import(s), i.span.start)
            }
            E::ChainExpression(c) => match &c.expression {
                ChainElement::CallExpression(c) => self.call(c),
                ChainElement::TSNonNullExpression(t) => self.expr(&t.expression),
                c => match c.as_member_expression() {
                    Some(m) => self.member(m),
                    None => self.node(Kind::Other, 0),
                },
            },
            E::ConditionalExpression(c) => {
                self.expr(&c.test);
                self.either(&[&c.consequent, &c.alternate], c.span.start)
            }
            E::LogicalExpression(l) => {
                if l.operator == LogicalOperator::And {
                    self.expr(&l.left);
                    self.expr(&l.right)
                } else {
                    self.either(&[&l.left, &l.right], l.span.start)
                }
            }
            E::BinaryExpression(b) if b.operator == BinaryOperator::Addition => {
                let mut parts = Vec::new();
                self.plus(b, &mut parts);
                self.node(Kind::Concat(parts.into()), b.span.start)
            }
            E::BinaryExpression(b) => {
                self.expr(&b.left);
                self.expr(&b.right);
                self.node(Kind::Other, b.span.start)
            }
            E::AssignmentExpression(a) => self.assign(a),
            E::TaggedTemplateExpression(t) => {
                let tag = self.expr(&t.tag);
                let parts = self.template(&t.quasi);
                self.node(Kind::Tagged(tag, parts.into()), t.span.start)
            }
            E::UnaryExpression(u) => {
                self.expr(&u.argument);
                let k = match (u.operator, &u.argument) {
                    (UnaryOperator::LogicalNot, E::NumericLiteral(n)) => Kind::Bool(n.value == 0.0),
                    _ => Kind::Other,
                };
                self.node(k, u.span.start)
            }
            e => {
                if let Some(m) = e.as_member_expression() {
                    return self.member(m);
                }
                // Whatever else it is, what's inside it still counts.
                walk::walk_expression(self, e);
                self.node(Kind::Other, 0)
            }
        }
    }
}

fn text(s: &StringLiteral<'_>) -> String {
    s.value.display().to_string()
}

fn key_name(k: &PropertyKey<'_>) -> Option<Box<str>> {
    match k {
        PropertyKey::StaticIdentifier(i) => Some(i.name.as_str().into()),
        PropertyKey::StaticStringLiteral(s) => Some(text(s).into()),
        PropertyKey::StaticNumericLiteral(n) => Some(format!("{}", n.value).into()),
        PropertyKey::PrivateIdentifier(p) => Some(format!("#{}", p.name.as_str()).into()),
        PropertyKey::StringLiteral(s) => Some(text(s).into()),
        PropertyKey::NumericLiteral(n) => Some(format!("{}", n.value).into()),
        _ => None,
    }
}

fn export_name(n: &ModuleExportName<'_>) -> Box<str> {
    match n {
        ModuleExportName::IdentifierName(i) => i.name.as_str().into(),
        ModuleExportName::IdentifierReference(i) => i.name.as_str().into(),
        ModuleExportName::StringLiteral(s) => text(s).into(),
    }
}

impl<'a> Visit<'a> for Lower<'_, '_> {
    fn visit_expression(&mut self, it: &Expression<'a>) {
        self.expr(it);
    }
    fn visit_function(&mut self, it: &Function<'a>, _: ScopeFlags) {
        self.function(it);
    }
    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        self.arrow(it);
    }
    fn visit_class(&mut self, it: &Class<'a>) {
        self.class(it);
    }
    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        let Some(init) = &it.init else { return };
        if let BindingPattern::BindingIdentifier(id) = &it.id {
            self.name = Some(id.name.as_str().into());
        }
        let n = self.expr(init);
        self.name = None;
        self.bind(&it.id, n);
    }
    fn visit_return_statement(&mut self, it: &ReturnStatement<'a>) {
        if let Some(a) = &it.argument {
            let n = self.expr(a);
            if let Some(f) = self.func() {
                self.p.funcs[f as usize].returns.push(n);
            }
        }
    }
    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        let from: Box<str> = text(&it.source).into();
        for s in it.specifiers.iter().flatten() {
            let (name, local): (Box<str>, &BindingIdentifier) = match s {
                ImportDeclarationSpecifier::ImportSpecifier(s) => {
                    (export_name(&s.imported), &s.local)
                }
                ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                    ("default".into(), &s.local)
                }
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => ("*".into(), &s.local),
            };
            let file = self.file;
            let n = self.node(Kind::Imported(file, from.clone(), name), it.span.start);
            if let Some(s) = self.sym(local) {
                self.p.syms[s as usize].push(n);
            }
        }
    }
    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        for s in &it.specifiers {
            let node = match &s.local {
                ModuleExportName::IdentifierReference(id) => self.reference(id),
                _ => continue,
            };
            let file = self.file as usize;
            self.p.files[file]
                .exports
                .insert(export_name(&s.exported), node);
        }
    }
    fn visit_export_from_declaration(&mut self, it: &ExportFromDeclaration<'a>) {
        let from: Box<str> = text(&it.source).into();
        let file = self.file;
        for s in &it.specifiers {
            let k = Kind::Imported(file, from.clone(), export_name(&s.local));
            let node = self.node(k, it.span.start);
            self.p.files[file as usize]
                .exports
                .insert(export_name(&s.exported), node);
        }
    }
    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        let file = self.file as usize;
        self.p.files[file].all_from.push(text(&it.source).into());
    }
    fn visit_export_default_declaration(&mut self, it: &ExportDefaultDeclaration<'a>) {
        let node = match &it.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(f) => self.function(f),
            ExportDefaultDeclarationKind::ClassDeclaration(c) => self.class(c),
            d => match d.as_expression() {
                Some(e) => self.expr(e),
                None => return,
            },
        };
        let file = self.file as usize;
        self.p.files[file].exports.insert("default".into(), node);
    }
}
