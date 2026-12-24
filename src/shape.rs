//! Whether an edit only changed what functions do. Anything else, like a new field, changes what's already in the
//! program's memory means, and then no function may be replaced.
use quote::ToTokens;
use std::{collections::BTreeMap, path::PathBuf};
use syn::{Block, ImplItem, Item, ReturnType, Signature, Stmt, TraitItem, visit::{self, Visit}};

struct Function { closures: Vec<String>, body: String, hidden: bool, name: String }
#[derive(Default)]
struct Shape { fixed: BTreeMap<String, (usize, String)>, functions: BTreeMap<String, Function> }

fn text(t: impl ToTokens) -> String { t.to_token_stream().to_string() }

struct Inside<'a> { closures: Vec<String>, shape: &'a mut Shape, at: String }
impl<'b> Visit<'b> for Inside<'_> {
    fn visit_expr_closure(&mut self, c: &'b syn::ExprClosure) { self.closures.push(text(c)) }
    fn visit_expr_async(&mut self, c: &'b syn::ExprAsync) { self.closures.push(text(c)) }
    fn visit_macro(&mut self, m: &'b syn::Macro) {
        // Can't be looked into. If it may have a closure, it counts as one.
        let t = text(m);
        if t.contains('|') || t.contains("async") || t.contains("static") { self.closures.push(t) }
    }
    fn visit_stmt(&mut self, s: &'b Stmt) { if let Stmt::Item(i) = s { let at = self.at.clone(); self.shape.item(i, &at) } else { visit::visit_stmt(self, s) } }
}

impl Shape {
    fn fix(&mut self, key: String, what: String) { let e = self.fixed.entry(key).or_insert((0, what)); e.0 += 1; }

    fn function(&mut self, at: &str, attrs: &[syn::Attribute], vis: String, sig: &Signature, b: &Block) {
        let head = format!("{at} {} {vis} {}", attrs.iter().filter(|a| !a.path().is_ident("doc")).map(text).collect::<String>(), text(sig));
        let mut v = Inside { closures: vec![], shape: self, at: format!("{at}::{}", sig.ident) };
        for s in &b.stmts { v.visit_stmt(s) }
        let closures = v.closures;
        // What these return is decided by what's inside.
        let hidden = sig.asyncness.is_some() || sig.constness.is_some() || matches!(&sig.output, ReturnType::Type(_, t) if text(t).split(' ').any(|w| w == "impl"));
        self.functions.insert(head, Function { closures, body: text(b), hidden, name: sig.ident.to_string() });
    }

    fn item(&mut self, i: &Item, at: &str) {
        match i {
            Item::Fn(f) => self.function(at, &f.attrs, text(&f.vis), &f.sig, &f.block),
            Item::Mod(m) if m.content.is_some() => { let at = format!("{at}::{}", m.ident); for i in &m.content.as_ref().unwrap().1 { self.item(i, &at) } }
            Item::Impl(x) => {
                let head = format!("{at} impl {} {} for {}", text(&x.generics), x.trait_.as_ref().map(|t| text(&t.1)).unwrap_or_default(), text(&x.self_ty));
                if x.trait_.is_some() { self.fix(head.clone(), head.clone()) }
                for m in &x.items { match m { ImplItem::Fn(f) => self.function(&head, &f.attrs, text(&f.vis), &f.sig, &f.block), m => self.fix(format!("{head} {}", text(m)), head.clone()) } }
            }
            Item::Trait(x) => {
                let head = format!("{at} trait {}", x.ident);
                let mut bare = x.clone();
                for m in &mut bare.items { if let TraitItem::Fn(f) = m && let Some(b) = f.default.take() { self.function(&head, &f.attrs, String::new(), &f.sig, &b) } }
                self.fix(format!("{at} {}", text(bare)), format!("the trait {}", x.ident));
            }
            Item::Use(_) => {}
            Item::Struct(x) => self.fix(format!("{at} {}", text(x)), format!("the struct {}", x.ident)),
            Item::Enum(x) => self.fix(format!("{at} {}", text(x)), format!("the enum {}", x.ident)),
            Item::Union(x) => self.fix(format!("{at} {}", text(x)), format!("the union {}", x.ident)),
            Item::Const(x) => self.fix(format!("{at} {}", text(x)), format!("the constant {}", x.ident)),
            Item::Static(x) => self.fix(format!("{at} {}", text(x)), format!("the static {}", x.ident)),
            Item::Type(x) => self.fix(format!("{at} {}", text(x)), format!("the type {}", x.ident)),
            x => self.fix(format!("{at} {}", text(x)), "a macro or a declaration".into()),
        }
    }

    fn of(s: &str) -> Option<Self> {
        let mut o = Shape::default();
        let f = syn::parse_file(s).ok()?;
        for a in &f.attrs { o.fix(text(a), "an attribute of the file".into()) }
        for i in &f.items { o.item(i, "") }
        Some(o)
    }
}

pub type Sources = BTreeMap<PathBuf, String>;

/// `None` if functions can be replaced, or why the program has to start again.
pub fn restart(old: &Sources, new: &Sources) -> Option<String> {
    for p in old.keys().chain(new.keys()) {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        let (Some(a), Some(b)) = (old.get(p), new.get(p)) else { return Some(format!("{name} was added or removed")) };
        if a == b { continue }
        if p.extension().is_none_or(|x| x != "rs") || name == "build.rs" { return Some(format!("{name} is read when it starts")) }
        let (Some(a), Some(b)) = (Shape::of(a), Shape::of(b)) else { return Some(format!("{name} can't be compared")) };
        for (x, y) in [(&a, &b), (&b, &a)] { if let Some((_, w)) = x.fixed.iter().find(|(k, v)| y.fixed.get(*k).map(|v| v.0) != Some(v.0)) { return Some(format!("{} changed", w.1)) } }
        for (k, x) in &a.functions {
            // One that's gone, or takes something else now, may still be called by what's running.
            let Some(y) = b.functions.get(k) else { return Some(format!("{}() is gone or takes something else", x.name)) };
            if x.body == y.body { continue }
            if x.name == "main" { return Some("main() only runs once".into()) }
            if x.hidden { return Some(format!("what {}() returns depends on its code", x.name)) }
            if x.closures != y.closures { return Some(format!("a closure in {}() changed, and the program may still hold the old one", x.name)) }
        }
        // A new method can be found instead of the one that was meant before, but then its callers are compiled again too.
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn why(a: &str, b: &str) -> Option<String> { let s = |x: &str| Sources::from([("a.rs".into(), x.to_owned())]); restart(&s(a), &s(b)) }
    #[test]
    fn functions_only() {
        assert_eq!(why("struct A{x:u8} impl A{fn f(&self)->u8{1}}", "struct A{x:u8}\n/// hi\nimpl A{fn f(&self)->u8{ let y=2; y } fn new(&self){}}"), None);
        assert_eq!(why("fn f(){}", "use std::fs; fn g(){} fn f(){ g() }"), None);
        assert_eq!(why("fn f(){ a(|x| x+1); b() }", "fn f(){ a(|x| x+1); c() }"), None);
    }
    #[test]
    fn everything_else() {
        for (a, b) in [("struct A{x:u8}", "struct A{x:u16}"), ("struct A{x:u8}", "struct A{x:u8,y:u8}"), ("#[repr(C)] struct A;", "struct A;"), ("enum E{A}", "enum E{A,B}"), ("const N:usize=1;", "const N:usize=2;"),
            ("static X:u8=1;", "static X:u8=2;"), ("fn f(a:u8){}", "fn f(a:u16){}"), ("fn main(){}", "fn main(){a()}"), ("fn f(){ a(|x| x) }", "fn f(){ a(|x| x+1) }"), ("fn f(){ a(move || x) }", "fn f(){ b(); }"),
            ("async fn f(){}", "async fn f(){a()}"), ("fn f()->impl Fn(){a}", "fn f()->impl Fn(){b}"), ("struct A;", "struct A; impl Drop for A{fn drop(&mut self){}}"), ("trait T{fn a();}", "trait T{fn b();fn a();}"),
            ("fn f(){ struct I{a:u8} }", "fn f(){ struct I{a:u16} }"), ("fn f(){}", "fn f(){ static X:u8=1; }"), ("fn f(){}", ""), ("mod m{struct A(u8);}", "mod m{struct A(u16);}"), ("impl T for A{const N:u8=1;}", "impl T for A{const N:u8=2;}"),
            ("thread_local!{static A:u8=1;}", "thread_local!{static A:u8=2;}"), ("fn f(){}", "fn f({")] { assert!(why(a, b).is_some(), "{a} -> {b}") }
    }
}
