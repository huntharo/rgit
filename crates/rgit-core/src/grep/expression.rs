//! Compile grep's infix pattern list once, then evaluate the same linear
//! program for each candidate line. All stacks are heap-backed.
use super::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Token {
    Pattern,
    And,
    Or,
    Not,
    Open,
    Close,
}

#[derive(Default)]
pub struct Options<'a> {
    pub max_count: Option<usize>,
    pub highlight: bool,
    pub include_ignored: bool,
    /// Pattern tokens consume the query's patterns from left to right.
    /// An empty list means an implicit disjunction of all patterns.
    pub tokens: &'a [Token],
    pub all_match: bool,
    pub only_matching: bool,
    pub column: bool,
    pub perl: bool,
    pub unicode: bool,
    pub show_function: bool,
    pub function_context: bool,
    /// Configuration stack for per-path diff drivers.
    pub config_settings: Option<&'a [crate::store::config_stack::Setting]>,
}

#[derive(Clone, Copy)]
enum Node {
    Term(usize),
    Not(usize),
    And(usize, usize),
    Or(usize, usize),
}

#[derive(Default)]
pub(super) struct Program {
    nodes: Vec<Node>,
    /// Each disjunct on the right spine must match somewhere in the file.
    required: Vec<usize>,
    pub negated: Vec<bool>,
}

fn invalid() -> Error {
    Error::UnsupportedCapability("invalid grep pattern expression")
}

impl Program {
    pub fn compile(count: usize, options: &Options<'_>) -> Result<Self, Error> {
        use Token::*;
        if !options.all_match && options.tokens.iter().all(|t| matches!(t, Pattern | Or)) {
            return Ok(Self::default());
        }
        let mut nodes = Vec::new();
        let mut operators = Vec::new();
        let mut values = Vec::new();
        let mut terms = 0;
        let mut operand = true;
        let tokens = options.tokens.iter().copied().chain(std::iter::repeat_n(
            Pattern,
            if options.tokens.is_empty() { count } else { 0 },
        ));
        for token in tokens {
            // --or is the implicit separator in Git, including next to groups.
            if token == Or {
                continue;
            }
            if !operand && matches!(token, Pattern | Not | Open) {
                while matches!(operators.last(), Some(And | Not)) {
                    reduce(
                        &mut nodes,
                        &mut values,
                        operators.pop().ok_or_else(invalid)?,
                    )?;
                }
                operators.push(Or);
                operand = true;
            }
            match token {
                Pattern => {
                    values.push(nodes.len());
                    nodes.push(Node::Term(terms));
                    terms += 1;
                    operand = false;
                }
                Open | Not => operators.push(token),
                And if !operand => {
                    while operators.last() == Some(&Not) {
                        operators.pop();
                        reduce(&mut nodes, &mut values, Not)?;
                    }
                    operators.push(And);
                    operand = true;
                }
                Close if !operand => loop {
                    let op = operators.pop().ok_or_else(invalid)?;
                    if op == Open {
                        break;
                    }
                    reduce(&mut nodes, &mut values, op)?;
                },
                _ => return Err(invalid()),
            }
        }
        if operand || terms != count {
            return Err(invalid());
        }
        while let Some(op) = operators.pop() {
            reduce(&mut nodes, &mut values, op)?;
        }
        let [mut root] = values[..] else {
            return Err(invalid());
        };
        let mut required = Vec::new();
        if options.all_match {
            while let Node::Or(left, right) = nodes[root] {
                required.push(left);
                root = right;
            }
            required.push(root);
        }
        // --column considers positive terms (negative terms with -v).
        let mut negated = vec![false; count];
        let mut polarity = vec![false; nodes.len()];
        for (idx, node) in nodes.iter().enumerate().rev() {
            match *node {
                Node::Term(n) => negated[n] = polarity[idx],
                Node::Not(a) => polarity[a] = !polarity[idx],
                Node::And(a, b) | Node::Or(a, b) => {
                    polarity[a] = polarity[idx];
                    polarity[b] = polarity[idx];
                }
            }
        }
        Ok(Self {
            nodes,
            required,
            negated,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn evaluate(
        &self,
        state: &mut State,
        hit: impl Fn(usize) -> bool,
        budget: &mut usize,
    ) -> Result<bool, Error> {
        super::charge(budget, self.nodes.len())?;
        let values = &mut state.values;
        values.clear();
        for node in &self.nodes {
            let result = match *node {
                Node::Term(i) => hit(i),
                Node::And(a, b) => values[a] && values[b],
                Node::Or(a, b) => values[a] || values[b],
                Node::Not(a) => !values[a],
            };
            values.push(result);
        }
        for (seen, &idx) in state.seen.iter_mut().zip(&self.required) {
            *seen |= values[idx];
        }
        values.last().copied().ok_or_else(invalid)
    }
}

#[derive(Default)]
pub(super) struct State {
    values: Vec<bool>,
    seen: Vec<bool>,
}

impl State {
    pub fn reset(&mut self, program: &Program) {
        self.seen.clear();
        self.seen.resize(program.required.len(), false);
    }

    pub fn complete(&self) -> bool {
        self.seen.iter().all(|&s| s)
    }
}

fn reduce(nodes: &mut Vec<Node>, values: &mut Vec<usize>, op: Token) -> Result<(), Error> {
    let rhs = values.pop().ok_or_else(invalid)?;
    let mut lhs = || values.pop().ok_or_else(invalid);
    let node = match op {
        Token::And => Node::And(lhs()?, rhs),
        Token::Or => Node::Or(lhs()?, rhs),
        Token::Not => Node::Not(rhs),
        _ => return Err(invalid()),
    };
    values.push(nodes.len());
    nodes.push(node);
    Ok(())
}
