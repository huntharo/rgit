use super::{Class, Error, Expr, Item, invalid, read};

/// Depth limits also bound compilation, assertion nesting and destruction.
const DEPTH: usize = 24;

pub(super) fn parse(raw: &[u8], fold: bool, unicode: bool) -> Result<Expr, Error> {
    if raw.len() > 4096 {
        return Err(invalid());
    }
    let mut parser = Parser {
        input: raw,
        fold,
        unicode,
        captures: 0,
        reference: 0,
    };
    let expr = parser.expression(0)?;
    if !parser.input.is_empty() || parser.reference > parser.captures {
        return Err(invalid());
    }
    Ok(expr)
}

struct Parser<'a> {
    input: &'a [u8],
    fold: bool,
    unicode: bool,
    captures: usize,
    reference: usize,
}

impl Parser<'_> {
    fn eat(&mut self, prefix: &[u8]) -> bool {
        if let Some(rest) = self.input.strip_prefix(prefix) {
            self.input = rest;
            true
        } else {
            false
        }
    }

    fn take(&mut self) -> Result<u8, Error> {
        let (&b, rest) = self.input.split_first().ok_or_else(invalid)?;
        self.input = rest;
        Ok(b)
    }

    fn expression(&mut self, depth: usize) -> Result<Expr, Error> {
        if depth > DEPTH {
            return Err(invalid());
        }
        let mut alternatives = Vec::new();
        loop {
            let mut terms = Vec::new();
            while !matches!(self.input.first(), None | Some(b')' | b'|')) {
                let atom = self.atom(depth)?;
                let term = self.quantify(atom)?;
                terms.push(term);
            }
            alternatives.push(Expr::Sequence(terms));
            if !self.eat(b"|") {
                break;
            }
        }
        Ok(Expr::Alternatives(alternatives))
    }

    fn atom(&mut self, depth: usize) -> Result<Expr, Error> {
        if self.eat(b"(") {
            return self.group(depth + 1);
        }
        if self.eat(b"^") {
            return Ok(Expr::Start(false));
        }
        if self.eat(b"$") {
            return Ok(Expr::End);
        }
        let mut class = Class {
            items: Vec::new(),
            negated: false,
            fold: self.fold,
        };
        if self.eat(b"[") {
            class.negated = self.eat(b"^");
            while class.items.is_empty() || !self.eat(b"]") {
                if self.input.starts_with(b"[:") {
                    return Err(invalid());
                }
                let start = self.item()?;
                if !self.input.starts_with(b"-]") && self.eat(b"-") {
                    let (Item::Char(a), Item::Char(b)) = (start, self.item()?) else {
                        return Err(invalid());
                    };
                    if a > b {
                        return Err(invalid());
                    }
                    class.items.push(Item::Range(a, b));
                } else {
                    class.items.push(start);
                }
            }
        } else if self.eat(b".") {
            class.negated = true;
        } else {
            match self.input {
                [b'\\', n @ b'1'..=b'9', rest @ ..] => {
                    if rest.first().is_some_and(u8::is_ascii_digit) {
                        return Err(invalid());
                    }
                    self.input = rest;
                    let slot = usize::from(n - b'0');
                    self.reference = self.reference.max(slot);
                    return Ok(Expr::Reference(slot, self.fold));
                }
                [b'\\', b @ (b'b' | b'B' | b'A' | b'z' | b'Z'), rest @ ..] => {
                    self.input = rest;
                    return Ok(match b {
                        b'A' => Expr::Start(true),
                        b'z' | b'Z' => Expr::End,
                        _ => Expr::Boundary(*b == b'b'),
                    });
                }
                [b'*' | b'+' | b'?', ..] => return Err(invalid()),
                _ => class.items.push(self.item()?),
            }
        }
        Ok(Expr::Consume(class))
    }

    fn group(&mut self, depth: usize) -> Result<Expr, Error> {
        let saved = self.fold;
        let mut slot = None;
        let mut assertion = None;
        if self.eat(b"?") {
            let enable = self.eat(b"i");
            if enable || self.eat(b"-i") {
                self.fold = enable;
                if self.eat(b")") {
                    return Ok(Expr::Sequence(Vec::new()));
                }
                if !self.eat(b":") {
                    return Err(invalid());
                }
            } else if !self.eat(b":") {
                let behind = self.eat(b"<");
                let positive = self.eat(b"=");
                if !positive && !self.eat(b"!") {
                    return Err(invalid());
                }
                assertion = Some((positive, behind));
            }
        } else {
            self.captures += 1;
            if self.captures <= 9 {
                slot = Some(self.captures);
            }
        }
        let sub = self.expression(depth)?;
        if !self.eat(b")") {
            return Err(invalid());
        }
        self.fold = saved;
        if let Some((positive, behind)) = assertion {
            let width = if behind {
                Some(sub.width().ok_or_else(invalid)?)
            } else {
                None
            };
            Ok(Expr::Look(Box::new(sub), positive, width))
        } else if let Some(slot) = slot {
            Ok(Expr::Group(Box::new(sub), slot))
        } else {
            Ok(sub)
        }
    }

    fn item(&mut self) -> Result<Item, Error> {
        if !self.eat(b"\\") {
            let (ch, len) = read(self.input, self.unicode).ok_or_else(invalid)?;
            self.input = &self.input[len..];
            return Ok(Item::Char(ch));
        }
        let b = self.take()?;
        let ch = match b {
            b'n' => '\n',
            b't' => '\t',
            b'r' => '\r',
            b'f' => '\x0c',
            b'a' => '\x07',
            b'e' => '\x1b',
            b'd' | b'D' | b'w' | b'W' | b's' | b'S' => return Ok(Item::Category(b)),
            b'x' => {
                let digits = self.input.get(..2).ok_or_else(invalid)?;
                let hex = std::str::from_utf8(digits).map_err(|_| invalid())?;
                self.input = &self.input[2..];
                char::from(u8::from_str_radix(hex, 16).map_err(|_| invalid())?)
            }
            b if b.is_ascii_punctuation() || b == b' ' => char::from(b),
            _ => return Err(invalid()),
        };
        Ok(Item::Char(ch))
    }

    fn number(&mut self) -> Result<usize, Error> {
        let mut n = 0;
        if !self.input.first().is_some_and(u8::is_ascii_digit) {
            return Err(invalid());
        }
        while self.input.first().is_some_and(u8::is_ascii_digit) {
            n = n * 10 + usize::from(self.take()? - b'0');
            if n > 8192 {
                return Err(invalid());
            }
        }
        Ok(n)
    }

    fn quantify(&mut self, atom: Expr) -> Result<Expr, Error> {
        let (min, max) = if self.eat(b"*") {
            (0, None)
        } else if self.eat(b"+") {
            (1, None)
        } else if self.eat(b"?") {
            (0, Some(1))
        } else if matches!(
            self.input,
            [b'{', b'0'..=b'9', ..] | [b'{', b',', b'0'..=b'9', ..]
        ) {
            self.take()?;
            let min = if self.input.starts_with(b",") {
                0
            } else {
                self.number()?
            };
            let max = if self.eat(b",") {
                if self.input.starts_with(b"}") {
                    None
                } else {
                    Some(self.number()?)
                }
            } else {
                Some(min)
            };
            if !self.eat(b"}") || max.is_some_and(|m| m < min) {
                return Err(invalid());
            }
            (min, max)
        } else {
            return Ok(atom);
        };
        if matches!(atom, Expr::Start(_) | Expr::End | Expr::Boundary(_)) {
            return Err(invalid());
        }
        Ok(Expr::Repeat(Box::new(atom), min, max, self.eat(b"?")))
    }
}
