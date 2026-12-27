#![forbid(unsafe_code)]
//! Closed app-owned UI templates and the typed live-renderer projection dialect.
//! Neither grants observation, model access or rendering authority.
mod parse;
pub mod bundle;
pub mod live;
pub mod document;
pub mod execution;

use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Syntax { Jsx, Tsx }
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Span { pub start: usize, pub end: usize }
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind { Syntax, Limit, Nesting, Duplicate, Value, Coverage, Stale }
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Diagnostic { pub kind: Kind, pub at: Span }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tag { Div, Heading, Paragraph, Span, Strong }
impl Tag {
    pub fn html(self) -> &'static str {
        match self {
            Self::Div => "div", Self::Heading => "h2", Self::Paragraph => "p",
            Self::Span => "span", Self::Strong => "strong",
        }
    }
}

pub struct Slot {
    pub key: String, // local template key, never a live TextSlot ID
    pub original: String,
    pub source: Span,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op { Open(Tag, Span), Literal(usize, Span), Close(Tag, Span) }
pub struct Plan { ops: Vec<Op>, slots: Vec<Slot> }
pub struct View<'a> { plan: &'a Plan, values: Vec<&'a str> }

fn safe(s: &str) -> bool {
    (1..=4096).contains(&s.len()) && !s.trim().is_empty()
        && !s.chars().any(|c| c.is_control() || matches!(c,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' | '\u{feff}'))
}

pub fn compile(src: &str, syntax: Syntax) -> Result<Plan, Diagnostic> {
    let root = parse::module(src, syntax)?;
    let mut plan = Plan { ops: Vec::new(), slots: Vec::new() };
    plan.lower(&root, None, &mut BTreeSet::new())?;
    Ok(plan)
}

impl Plan {
    fn lower(&mut self, node: &parse::Ast<'_>, parent: Option<Tag>,
             seen: &mut BTreeSet<String>) -> Result<(), Diagnostic> {
        use parse::Ast;
        match node {
            Ast::Element(tag, open, children, close) => {
                if parent.is_some() && parent != Some(Tag::Div)
                    && !matches!(*tag, Tag::Span | Tag::Strong) {
                    return Err(Diagnostic { kind: Kind::Nesting, at: *open });
                }
                self.ops.push(Op::Open(*tag, *open));
                for child in children { self.lower(child, Some(*tag), seen)?; }
                self.ops.push(Op::Close(*tag, *close));
            }
            Ast::Text(key, value, at) => {
                let err = |kind| Diagnostic { kind, at: *at };
                if parent.is_none() { return Err(err(Kind::Nesting)); }
                if !safe(value) { return Err(err(Kind::Value)); }
                if self.slots.len() >= 64 { return Err(err(Kind::Limit)); }
                if !seen.insert((*key).to_owned()) { return Err(err(Kind::Duplicate)); }
                self.ops.push(Op::Literal(self.slots.len(), *at));
                self.slots.push(Slot { key: (*key).to_owned(),
                    original: (*value).to_owned(), source: *at });
            }
        }
        Ok(())
    }

    pub fn slots(&self) -> &[Slot] { &self.slots }
    pub fn original(&self) -> View<'_> {
        View { plan: self, values: self.slots.iter().map(|s| s.original.as_str()).collect() }
    }

    /// Offline whole-template projection. Never authenticates live app data.
    pub fn project<'a>(&'a self, snapshot: &Plan, ordered: &[(&str, &'a str)]) -> Result<View<'a>, Diagnostic> {
        if !std::ptr::eq(self, snapshot) {
            return Err(Diagnostic { kind: Kind::Stale, at: Span { start: 0, end: 0 } });
        }
        if ordered.len() != self.slots.len() {
            return Err(Diagnostic { kind: Kind::Coverage, at: Span { start: 0, end: 0 } });
        }
        let mut values = Vec::with_capacity(ordered.len());
        let mut bytes = 0;
        for (slot, &(key, text)) in self.slots.iter().zip(ordered) {
            let err = |kind| Diagnostic { kind, at: slot.source };
            if key != slot.key.as_str() { return Err(err(Kind::Coverage)); }
            if !safe(text) { return Err(err(Kind::Value)); }
            bytes += text.len();
            if bytes > 32768 { return Err(err(Kind::Limit)); }
            values.push(text);
        }
        Ok(View { plan: self, values })
    }
}

impl View<'_> {
    /// Native ports consume typed structure and literal values in order.
    pub fn visit(&self, mut emit: impl FnMut(Op, Option<&str>)) {
        for &op in &self.plan.ops {
            emit(op, match op { Op::Literal(i, _) => Some(self.values[i]), _ => None });
        }
    }
    pub fn html(&self) -> String {
        let mut out = String::new();
        self.visit(|op, value| match op {
            Op::Open(tag, _) => { out.push('<'); out.push_str(tag.html()); out.push('>'); }
            Op::Close(tag, _) => { out.push_str("</"); out.push_str(tag.html()); out.push('>'); }
            Op::Literal(_, _) => for ch in value.unwrap_or_default().chars() {
                match ch {
                    '&' => out.push_str("&amp;"), '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"), _ => out.push(ch),
                }
            },
        });
        out
    }

    /// External JSON only. A fixed browser adapter consumes these events.
    pub fn react_data(&self) -> String {
        let mut out = String::from("[1");
        self.visit(|op, value| {
            out.push(',');
            let (opcode, text) = match op {
                Op::Open(tag, _) => ("o", tag.html()),
                Op::Close(tag, _) => ("c", tag.html()),
                Op::Literal(_, _) => ("t", value.unwrap_or_default()),
            };
            out.push_str("[\""); out.push_str(opcode); out.push_str("\",\"");
            for ch in text.chars() {
                match ch {
                    '"' => out.push_str("\\\""), '\\' => out.push_str("\\\\"),
                    '<' => out.push_str("\\u003c"), '>' => out.push_str("\\u003e"),
                    '&' => out.push_str("\\u0026"), _ => out.push(ch),
                }
            }
            out.push_str("\"]");
        });
        out.push(']');
        out
    }
}

#[cfg(test)]
mod tests;
