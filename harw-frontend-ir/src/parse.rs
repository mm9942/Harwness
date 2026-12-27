use super::{Diagnostic, Kind, Span, Syntax, Tag};

pub(super) enum Ast<'a> {
    Element(Tag, Span, Vec<Ast<'a>>, Span),
    Text(&'a str, &'a str, Span),
}
struct Parser<'a> { src: &'a str, pos: usize, count: usize }

pub(super) fn module(src: &str, syntax: Syntax) -> Result<Ast<'_>, Diagnostic> {
    let mut p = Parser { src, pos: 0, count: 0 };
    if src.len() > 32768 { return Err(p.err(Kind::Limit)); }
    p.take("export default (")?;
    let root = p.element(1)?;
    p.take(")")?;
    if syntax == Syntax::Tsx && p.rest().starts_with(" satisfies JSX.Element") {
        p.take(" satisfies JSX.Element")?;
    }
    p.take(";")?;
    if !matches!(p.rest(), "" | "\n" | "\r\n") { return Err(p.err(Kind::Syntax)); }
    Ok(root)
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str { &self.src[self.pos..] }
    fn err(&self, kind: Kind) -> Diagnostic {
        let end = self.pos + self.rest().chars().next().map_or(0, char::len_utf8);
        Diagnostic { kind, at: Span { start: self.pos, end } }
    }
    fn take(&mut self, token: &str) -> Result<(), Diagnostic> {
        if !self.rest().starts_with(token) { return Err(self.err(Kind::Syntax)); }
        self.pos += token.len();
        Ok(())
    }
    fn until(&mut self, delimiter: char) -> Result<&'a str, Diagnostic> {
        let start = self.pos;
        let n = self.rest().find(delimiter).ok_or_else(|| self.err(Kind::Syntax))?;
        self.pos += n;
        Ok(&self.src[start..self.pos])
    }
    fn element(&mut self, depth: usize) -> Result<Ast<'a>, Diagnostic> {
        self.count += 1;
        if depth > 32 || self.count > 512 { return Err(self.err(Kind::Limit)); }
        let start = self.pos;
        if self.rest().starts_with("<Text ") {
            self.take("<Text id=\"")?;
            let key_start = self.pos;
            let key = self.until('"')?;
            if !(1..=64).contains(&key.len()) ||
                !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
                return Err(Diagnostic { kind: Kind::Syntax,
                    at: Span { start: key_start, end: self.pos } });
            }
            self.take("\">")?;
            let start = self.pos;
            let value = self.until('<')?;
            if let Some(i) = value.find(['&', '{', '}', '>']) {
                self.pos = start + i;
                return Err(self.err(Kind::Syntax));
            }
            let end = self.pos;
            self.take("</Text>")?;
            return Ok(Ast::Text(key, value, Span { start, end }));
        }
        self.take("<")?;
        let name = self.until('>')?;
        let tag = match name {
            "div" => Tag::Div, "h2" => Tag::Heading, "p" => Tag::Paragraph,
            "span" => Tag::Span, "strong" => Tag::Strong,
            _ => return Err(Diagnostic { kind: Kind::Syntax,
                at: Span { start: start + 1, end: self.pos } }),
        };
        self.take(">")?;
        let open = Span { start, end: self.pos };
        let mut children = Vec::new();
        while !self.rest().starts_with("</") {
            children.push(self.element(depth + 1)?);
        }
        if children.is_empty() { return Err(self.err(Kind::Syntax)); }
        let start = self.pos;
        self.take("</")?;
        self.take(name)?;
        self.take(">")?;
        Ok(Ast::Element(tag, open, children, Span { start, end: self.pos }))
    }
}
