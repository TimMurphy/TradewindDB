//! Checks and evaluates expressions.

use std::borrow::Cow;
use std::cmp::Ordering;

use crate::error::{Error, Result};
use crate::sql::ast::{
    Aggregate, CompareOp, Expr, Function, Kind, Name, Operator, Subquery, Summary,
};
use crate::value::{DataType, Value};

/// Finds the place and type of a column.
pub type Resolve<'r> = dyn Fn(&Name) -> Result<(usize, ExprType)> + 'r;

/// Runs the subqueries of an expression while that is evaluated.
pub trait Runner {
    /// The value of a subquery for a row of the query around it.
    fn run(&mut self, subquery: &Subquery<usize>, row: &[Value]) -> Result<Value>;
}

/// For expressions that can't have any.
impl Runner for () {
    fn run(&mut self, _: &Subquery<usize>, _: &[Value]) -> Result<Value> {
        unreachable!("there is no subquery here")
    }
}

/// An expression's type, or `None` if it is always `NULL`.
pub type ExprType = Option<DataType>;

/// Resolves the column names in an expression with `resolve`, which returns a
/// column's index and type, and checks that every operand's type is right.
/// Aggregates aren't allowed.
pub fn bind(expr: Expr, resolve: &Resolve) -> Result<(Expr<usize>, ExprType)> {
    let (expr, data_type) = bind_with_aggregates(expr, resolve)?;
    match find_aggregate(&expr) {
        None => Ok((expr, data_type)),
        Some(aggregate) => Err(Error::Semantic(format!(
            "{} can only be used in the result, HAVING and ORDER BY of a query",
            aggregate.function.name()
        ))),
    }
}

/// Marks the columns that an expression uses.
pub fn add_columns(expr: &Expr<usize>, columns: &mut [bool]) {
    if let Expr::Column(column) = expr {
        columns[*column] = true;
    }
    expr.for_each_child(&mut |child| add_columns(child, columns));
}

/// The first aggregate in an expression.
pub fn find_aggregate(expr: &Expr<usize>) -> Option<&Aggregate<usize>> {
    if let Expr::Aggregate(aggregate) = expr {
        return Some(aggregate);
    }
    let mut found = None;
    expr.for_each_child(&mut |operand| found = found.or_else(|| find_aggregate(operand)));
    found
}

/// Like [`bind`], but allows aggregates.
pub fn bind_with_aggregates(expr: Expr, resolve: &Resolve) -> Result<(Expr<usize>, ExprType)> {
    // The types of the operands, or of the column if it is one.
    let mut types = Vec::new();
    let mut column_type = None;
    let bound = expr.map_children(
        &mut |name| {
            let (index, data_type) = resolve(&name)?;
            column_type = Some(data_type);
            Ok(index)
        },
        &mut |operand| {
            let (operand, data_type) = bind_with_aggregates(operand, resolve)?;
            types.push(data_type);
            Ok(operand)
        },
    )?;
    let data_type = match column_type {
        Some(data_type) => data_type,
        None => type_of(&bound, &types)?,
    };
    Ok((bound, data_type))
}

/// The type of an expression that isn't a column, whose direct operands have
/// these types. Fails if one of them is wrong.
fn type_of(expr: &Expr<usize>, types: &[ExprType]) -> Result<ExprType> {
    let all = |types: &[ExprType], expected, user: &str| {
        let mut types = types.iter();
        types.try_for_each(|data_type| check_type(*data_type, expected, user))
    };
    // Compares the first operand with the rest.
    let comparable = || {
        let mut others = types[1..].iter();
        others.try_for_each(|other| check_comparable(types[0], *other))
    };
    let boolean = Some(DataType::Boolean);
    Ok(match expr {
        Expr::Literal(value) => value.data_type(),
        Expr::Parameter(_) => unreachable!("values have taken their place"),
        Expr::Column(_) => unreachable!("only the table knows its type"),
        Expr::Negate(_) => {
            all(types, DataType::Integer, "'-'")?;
            Some(DataType::Integer)
        }
        Expr::Not(_) => {
            all(types, DataType::Boolean, "NOT")?;
            boolean
        }
        Expr::IsNull { .. } => boolean,
        Expr::Compare(..) | Expr::In { .. } | Expr::Between { .. } => {
            comparable()?;
            boolean
        }
        Expr::And(_) => {
            all(types, DataType::Boolean, "AND")?;
            boolean
        }
        Expr::Or(_) => {
            all(types, DataType::Boolean, "OR")?;
            boolean
        }
        Expr::Calculate(_, rest) => {
            // All of a chain is either text or numbers, by how it is parsed.
            let data_type = match rest[0].0 {
                Operator::Concat => DataType::Text,
                _ => DataType::Integer,
            };
            // The first operand belongs to the first operator too.
            let operators = rest[..1].iter().chain(rest).map(|(operator, _)| *operator);
            for (operator, operand_type) in operators.zip(types) {
                check_type(*operand_type, data_type, &format!("'{}'", symbol(operator)))?;
            }
            Some(data_type)
        }
        Expr::Subquery(subquery) => match subquery.kind {
            Kind::Exists => boolean,
            Kind::Value => subquery.query.data_type,
            Kind::In => {
                check_comparable(types[0], subquery.query.data_type)?;
                boolean
            }
        },
        Expr::Call(function, _) => type_of_call(*function, types)?,
        Expr::Aggregate(aggregate) => type_of_aggregate(aggregate, types)?,
        Expr::Like { escape, .. } => {
            all(&types[..2], DataType::Text, "LIKE")?;
            if escape.is_some() {
                all(&types[2..], DataType::Text, "ESCAPE")?;
            }
            boolean
        }
        Expr::Case {
            operand, branches, ..
        } => {
            let (operand, types) = types.split_at(usize::from(operand.is_some()));
            let mut common = None;
            for (number, data_type) in types.iter().enumerate() {
                // Conditions and results take turns, and ELSE comes last.
                if number % 2 == 1 || number == 2 * branches.len() {
                    unify(&mut common, *data_type, "CASE")?;
                } else if let [operand] = operand {
                    check_comparable(*operand, *data_type)?;
                } else {
                    check_type(*data_type, DataType::Boolean, "WHEN")?;
                }
            }
            common
        }
    })
}

fn type_of_aggregate(aggregate: &Aggregate<usize>, types: &[ExprType]) -> Result<ExprType> {
    let name = aggregate.function.name();
    if let Some(inner) = aggregate.operand.as_ref().and_then(find_aggregate) {
        return Err(Error::Semantic(format!(
            "{name} can't contain another aggregate, but found {}",
            inner.function.name()
        )));
    }
    Ok(match aggregate.function {
        Summary::Count => Some(DataType::Integer),
        Summary::Sum => {
            check_type(types[0], DataType::Integer, name)?;
            Some(DataType::Integer)
        }
        Summary::Min | Summary::Max => types[0],
    })
}

fn type_of_call(function: Function, types: &[ExprType]) -> Result<ExprType> {
    let count = types.len();
    let (fits, expected) = match function {
        Function::Coalesce => (count >= 1, "at least one value"),
        Function::Substr => (count == 2 || count == 3, "a text and one or two numbers"),
        _ => (count == 1, "one value"),
    };
    let name = function.name();
    if !fits {
        return Err(Error::Semantic(format!(
            "{name} needs {expected}, but was given {count}"
        )));
    }
    Ok(match function {
        Function::Coalesce => {
            let mut common = None;
            for data_type in types {
                unify(&mut common, *data_type, name)?;
            }
            common
        }
        Function::Abs => {
            check_type(types[0], DataType::Integer, name)?;
            Some(DataType::Integer)
        }
        Function::Length => {
            check_type(types[0], DataType::Text, name)?;
            Some(DataType::Integer)
        }
        Function::Lower | Function::Upper | Function::Substr => {
            check_type(types[0], DataType::Text, name)?;
            for data_type in &types[1..] {
                check_type(*data_type, DataType::Integer, name)?;
            }
            Some(DataType::Text)
        }
    })
}

/// Binds an expression that has to be of type `expected`, or `NULL`. `user`
/// names what needs it, for the error message.
pub fn bind_as(
    expr: Expr,
    expected: DataType,
    user: &str,
    resolve: &Resolve,
) -> Result<Expr<usize>> {
    let (expr, actual) = bind(expr, resolve)?;
    check_type(actual, expected, user)?;
    Ok(expr)
}

pub fn check_type(actual: ExprType, expected: DataType, user: &str) -> Result<()> {
    match actual {
        Some(actual) if actual != expected => Err(Error::Type(format!(
            "{user} needs {expected}, but was given {actual}"
        ))),
        _ => Ok(()),
    }
}

pub fn check_comparable(left: ExprType, right: ExprType) -> Result<()> {
    match (left, right) {
        (Some(left), Some(right)) if left != right => Err(Error::Type(format!(
            "{left} can't be compared with {right}"
        ))),
        _ => Ok(()),
    }
}

/// Adds another type to what the results of `what` have in common.
fn unify(common: &mut ExprType, other: ExprType, what: &str) -> Result<()> {
    match (*common, other) {
        (Some(common), Some(other)) if common != other => Err(Error::Type(format!(
            "the results of {what} are of different types, {common} and {other}"
        ))),
        _ => {
            *common = common.or(other);
            Ok(())
        }
    }
}

/// Whether an expression has the same value for every row, and can be evaluated
/// without running a subquery.
pub fn is_constant(expr: &Expr<usize>) -> bool {
    let mut constant = !matches!(
        expr,
        Expr::Column(_) | Expr::Aggregate(_) | Expr::Subquery(_)
    );
    expr.for_each_child(&mut |operand| constant = constant && is_constant(operand));
    constant
}

/// Evaluates a bound expression for a row, which must have the columns that
/// the expression was bound to.
pub fn evaluate(expr: &Expr<usize>, row: &[Value], runner: &mut dyn Runner) -> Result<Value> {
    value(expr, row, runner).map(Cow::into_owned)
}

/// Like [`evaluate`], but doesn't copy values that are there already.
///
/// Each kind of expression has a function of its own, because without
/// optimizations, a function takes as much of the stack as all of its branches
/// together.
pub fn value<'a>(
    expr: &'a Expr<usize>,
    row: &'a [Value],
    runner: &mut dyn Runner,
) -> Result<Cow<'a, Value>> {
    match expr {
        Expr::Literal(value) => Ok(Cow::Borrowed(value)),
        Expr::Column(index) => Ok(Cow::Borrowed(&row[*index])),
        Expr::Calculate(first, rest) => calculate_all(first, rest, row, runner),
        Expr::Call(Function::Coalesce, arguments) => coalesce(arguments, row, runner),
        Expr::Call(function, arguments) => call(*function, arguments, row, runner).map(Cow::Owned),
        Expr::Case {
            operand,
            branches,
            otherwise,
        } => case(
            operand.as_deref(),
            branches,
            otherwise.as_deref(),
            row,
            runner,
        ),
        Expr::Negate(operand) => negate(operand, row, runner).map(Cow::Owned),
        Expr::Subquery(subquery) => runner.run(subquery, row).map(Cow::Owned),
        _ => truth_value(expr, row, runner),
    }
}

/// The value of an expression that is always `BOOLEAN` or `NULL`.
fn truth_value<'a>(
    expr: &'a Expr<usize>,
    row: &[Value],
    runner: &mut dyn Runner,
) -> Result<Cow<'a, Value>> {
    let truth = match expr {
        Expr::IsNull { operand, negated } => {
            is_null(operand, row, runner)?.map(|null| null != *negated)
        }
        Expr::Compare(op, left, right) => compare(*op, left, right, row, runner)?,
        Expr::Not(operand) => truth(operand, row, runner)?.map(|b| !b),
        Expr::And(terms) => chain(terms, row, runner, false)?,
        Expr::Or(terms) => chain(terms, row, runner, true)?,
        Expr::In {
            operand,
            list,
            negated,
        } => is_in(operand, list, row, runner)?.map(|found| found != *negated),
        Expr::Between {
            operand,
            low,
            high,
            negated,
        } => is_between(operand, low, high, row, runner)?.map(|inside| inside != *negated),
        Expr::Like {
            operand,
            pattern,
            escape,
            negated,
        } => like(operand, pattern, escape.as_deref(), row, runner)?.map(|fits| fits != *negated),
        _ => unreachable!("the caller takes care of the rest"),
    };
    Ok(Cow::Owned(truth.map_or(Value::Null, Value::Boolean)))
}

fn negate(operand: &Expr<usize>, row: &[Value], runner: &mut dyn Runner) -> Result<Value> {
    Ok(match *value(operand, row, runner)? {
        Value::Integer(i) => {
            let negated = i.checked_neg();
            Value::Integer(negated.ok_or_else(|| out_of_range(format_args!("-({i})")))?)
        }
        _ => Value::Null,
    })
}

fn is_null(operand: &Expr<usize>, row: &[Value], runner: &mut dyn Runner) -> Result<Option<bool>> {
    Ok(Some(*value(operand, row, runner)? == Value::Null))
}

fn compare(
    op: CompareOp,
    left: &Expr<usize>,
    right: &Expr<usize>,
    row: &[Value],
    runner: &mut dyn Runner,
) -> Result<Option<bool>> {
    let left = value(left, row, runner)?;
    let ordering = left.sql_cmp(&*value(right, row, runner)?);
    Ok(ordering.map(|ordering| matches(op, ordering)))
}

fn calculate_all<'a>(
    first: &'a Expr<usize>,
    rest: &[(Operator, Expr<usize>)],
    row: &'a [Value],
    runner: &mut dyn Runner,
) -> Result<Cow<'a, Value>> {
    let mut result = value(first, row, runner)?;
    for (operator, operand) in rest {
        let operand = value(operand, row, runner)?;
        result = Cow::Owned(calculate(*operator, result, &operand)?);
    }
    Ok(result)
}

fn coalesce<'a>(
    arguments: &'a [Expr<usize>],
    row: &'a [Value],
    runner: &mut dyn Runner,
) -> Result<Cow<'a, Value>> {
    for argument in arguments {
        let value = value(argument, row, runner)?;
        if *value != Value::Null {
            return Ok(value);
        }
    }
    Ok(Cow::Owned(Value::Null))
}

fn is_in(
    operand: &Expr<usize>,
    list: &[Expr<usize>],
    row: &[Value],
    runner: &mut dyn Runner,
) -> Result<Option<bool>> {
    let operand = value(operand, row, runner)?;
    let mut found = Some(false);
    for other in list {
        match operand.sql_cmp(&*value(other, row, runner)?) {
            Some(Ordering::Equal) => return Ok(Some(true)),
            Some(_) => {}
            None => found = None,
        }
    }
    Ok(found)
}

fn is_between(
    operand: &Expr<usize>,
    low: &Expr<usize>,
    high: &Expr<usize>,
    row: &[Value],
    runner: &mut dyn Runner,
) -> Result<Option<bool>> {
    let operand = value(operand, row, runner)?;
    let above = operand
        .sql_cmp(&*value(low, row, runner)?)
        .map(Ordering::is_ge);
    let below = operand
        .sql_cmp(&*value(high, row, runner)?)
        .map(Ordering::is_le);
    Ok(match (above, below) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    })
}

fn like(
    operand: &Expr<usize>,
    pattern: &Expr<usize>,
    escape: Option<&Expr<usize>>,
    row: &[Value],
    runner: &mut dyn Runner,
) -> Result<Option<bool>> {
    let operand = value(operand, row, runner)?;
    let pattern = value(pattern, row, runner)?;
    let escape = escape
        .map(|escape| value(escape, row, runner))
        .transpose()?;
    let escape = match escape.as_deref() {
        None => None,
        Some(Value::Text(escape)) => Some(single_char(escape)?),
        Some(_) => return Ok(None),
    };
    match (&*operand, &*pattern) {
        (Value::Text(text), Value::Text(pattern)) => {
            Ok(Some(is_like(text, &parse_pattern(pattern, escape)?)))
        }
        _ => Ok(None),
    }
}

fn case<'a>(
    operand: Option<&'a Expr<usize>>,
    branches: &'a [(Expr<usize>, Expr<usize>)],
    otherwise: Option<&'a Expr<usize>>,
    row: &'a [Value],
    runner: &mut dyn Runner,
) -> Result<Cow<'a, Value>> {
    let operand = match operand {
        Some(operand) => Some(value(operand, row, runner)?),
        None => None,
    };
    for (condition, result) in branches {
        let applies = match &operand {
            None => truth(condition, row, runner)? == Some(true),
            Some(operand) => {
                operand.sql_cmp(&*value(condition, row, runner)?) == Some(Ordering::Equal)
            }
        };
        if applies {
            return value(result, row, runner);
        }
    }
    match otherwise {
        Some(result) => value(result, row, runner),
        None => Ok(Cow::Owned(Value::Null)),
    }
}

fn out_of_range(what: impl std::fmt::Display) -> Error {
    Error::Arithmetic(format!("{what} is out of range"))
}

fn symbol(operator: Operator) -> &'static str {
    match operator {
        Operator::Add => "+",
        Operator::Subtract => "-",
        Operator::Multiply => "*",
        Operator::Divide => "/",
        Operator::Remainder => "%",
        Operator::Concat => "||",
    }
}

fn calculate(operator: Operator, left: Cow<Value>, right: &Value) -> Result<Value> {
    let (a, b) = match (&*left, right) {
        (Value::Integer(a), Value::Integer(b)) => (*a, *b),
        (Value::Text(_), Value::Text(b)) => {
            // The left one is often the result so far, and then isn't copied.
            let Value::Text(mut text) = left.into_owned() else {
                unreachable!("this was a text before")
            };
            text.push_str(b);
            return Ok(Value::Text(text));
        }
        _ => return Ok(Value::Null),
    };
    let result = match operator {
        Operator::Add => a.checked_add(b),
        Operator::Subtract => a.checked_sub(b),
        Operator::Multiply => a.checked_mul(b),
        Operator::Divide | Operator::Remainder if b == 0 => {
            return Err(Error::Arithmetic(format!("{a} can't be divided by zero")));
        }
        Operator::Divide => a.checked_div(b),
        // The only one that doesn't fit before the remainder is taken is the
        // smallest number divided by -1, which leaves 0.
        Operator::Remainder => Some(a.wrapping_rem(b)),
        Operator::Concat => None,
    };
    let result =
        result.ok_or_else(|| out_of_range(format_args!("{a} {} {b}", symbol(operator))))?;
    Ok(Value::Integer(result))
}

/// Calls any function but `COALESCE`. All of these give `NULL` for a `NULL`.
fn call(
    function: Function,
    arguments: &[Expr<usize>],
    row: &[Value],
    runner: &mut dyn Runner,
) -> Result<Value> {
    let mut values = Vec::with_capacity(arguments.len());
    for argument in arguments {
        values.push(value(argument, row, runner)?);
    }
    apply(function, &values)
}

fn apply(function: Function, arguments: &[Cow<Value>]) -> Result<Value> {
    let arguments: Vec<&Value> = arguments.iter().map(|value| &**value).collect();
    Ok(match (function, &arguments[..]) {
        (Function::Abs, [Value::Integer(i)]) => Value::Integer(
            i.checked_abs()
                .ok_or_else(|| out_of_range(format_args!("ABS({i})")))?,
        ),
        (Function::Length, [Value::Text(text)]) => Value::Integer(text.chars().count() as i64),
        (Function::Lower, [Value::Text(text)]) => Value::Text(text.to_ascii_lowercase()),
        (Function::Upper, [Value::Text(text)]) => Value::Text(text.to_ascii_uppercase()),
        (Function::Substr, [Value::Text(text), Value::Integer(start)]) => {
            Value::Text(substring(text, *start, None))
        }
        (
            Function::Substr,
            [
                Value::Text(text),
                Value::Integer(start),
                Value::Integer(length),
            ],
        ) => {
            if *length < 0 {
                return Err(Error::Arithmetic(format!(
                    "SUBSTR can't take {length} characters"
                )));
            }
            Value::Text(substring(text, *start, Some(*length)))
        }
        _ => Value::Null,
    })
}

/// Takes `length` characters from `start`, or all from there, where the first
/// has the number 1. Places before the first count too, but have no characters.
fn substring(text: &str, start: i64, length: Option<i64>) -> String {
    let skipped = usize::try_from(start.saturating_sub(1)).unwrap_or(0);
    let rest = text.chars().skip(skipped);
    let Some(length) = length else {
        return rest.collect();
    };
    let end = start.saturating_add(length);
    let taken = usize::try_from(end.saturating_sub(start.max(1))).unwrap_or(0);
    rest.take(taken).collect()
}

/// One part of a pattern for `LIKE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    One(char),
    AnyOne,
    AnyNumber,
}

fn single_char(text: &str) -> Result<char> {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok(c),
        _ => Err(Error::Arithmetic("ESCAPE needs a single character".into())),
    }
}

fn parse_pattern(pattern: &str, escape: Option<char>) -> Result<Vec<Part>> {
    let (mut parts, mut chars) = (Vec::new(), pattern.chars());
    while let Some(c) = chars.next() {
        parts.push(match c {
            c if Some(c) == escape => Part::One(chars.next().ok_or_else(|| {
                Error::Arithmetic("a pattern for LIKE ends with its ESCAPE character".into())
            })?),
            '_' => Part::AnyOne,
            '%' => Part::AnyNumber,
            c => Part::One(c),
        });
    }
    Ok(parts)
}

/// If the text stops fitting, only the last `%` can have been given too few
/// characters, so there is never a need to go back further than that.
fn is_like(text: &str, pattern: &[Part]) -> bool {
    let (mut rest, mut at) = (text.chars(), 0);
    // Where to go on after the last `%`: the part, and the text it would leave.
    let mut retry: Option<(usize, std::str::Chars)> = None;
    loop {
        let mut next = rest.clone();
        let c = next.next();
        match (pattern.get(at), c) {
            (None, None) => return true,
            (Some(Part::AnyNumber), _) => {
                at += 1;
                retry = Some((at, rest.clone()));
                continue;
            }
            (Some(Part::AnyOne), Some(_)) => {
                at += 1;
                rest = next;
                continue;
            }
            (Some(Part::One(expected)), Some(c)) if *expected == c => {
                at += 1;
                rest = next;
                continue;
            }
            // Giving more of the text away doesn't help.
            (_, None) => return false,
            _ => {}
        }
        let Some((part, text)) = &mut retry else {
            return false;
        };
        text.next();
        at = *part;
        rest = text.clone();
    }
}

/// Evaluates a condition. `None` stands for unknown.
pub fn truth(expr: &Expr<usize>, row: &[Value], runner: &mut dyn Runner) -> Result<Option<bool>> {
    Ok(match *value(expr, row, runner)? {
        Value::Boolean(b) => Some(b),
        _ => None,
    })
}

/// Whether a condition is true. Unlike [`truth`], this doesn't go on after a term
/// that is unknown, which makes no difference for rows that are kept only then.
pub fn is_true(expr: &Expr<usize>, row: &[Value], runner: &mut dyn Runner) -> Result<bool> {
    let Expr::And(terms) = expr else {
        return Ok(truth(expr, row, runner)? == Some(true));
    };
    for term in terms {
        if !is_true(term, row, runner)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Evaluates AND or OR. One term equal to `decisive` (false for AND, true for
/// OR) settles the result; otherwise one unknown term makes it unknown.
fn chain(
    terms: &[Expr<usize>],
    row: &[Value],
    runner: &mut dyn Runner,
    decisive: bool,
) -> Result<Option<bool>> {
    let mut result = Some(!decisive);
    for term in terms {
        match truth(term, row, runner)? {
            Some(b) if b == decisive => return Ok(Some(decisive)),
            Some(_) => {}
            None => result = None,
        }
    }
    Ok(result)
}

fn matches(op: CompareOp, ordering: Ordering) -> bool {
    match op {
        CompareOp::Eq => ordering.is_eq(),
        CompareOp::NotEq => ordering.is_ne(),
        CompareOp::Less => ordering.is_lt(),
        CompareOp::LessEq => ordering.is_le(),
        CompareOp::Greater => ordering.is_gt(),
        CompareOp::GreaterEq => ordering.is_ge(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Random;

    /// The obvious way, which can take very long.
    fn is_like_slowly(text: &[char], pattern: &[Part]) -> bool {
        match (pattern.split_first(), text.split_first()) {
            (None, None) => true,
            (Some((Part::AnyNumber, pattern)), _) => {
                (0..=text.len()).any(|count| is_like_slowly(&text[count..], pattern))
            }
            (Some((Part::AnyOne, pattern)), Some((_, text))) => is_like_slowly(text, pattern),
            (Some((Part::One(a), pattern)), Some((b, text))) => {
                a == b && is_like_slowly(text, pattern)
            }
            _ => false,
        }
    }

    #[test]
    fn patterns_fit_as_they_should() {
        let mut random = Random::new(3);
        let mut count = 0;
        for _ in 0..20_000 {
            let mut make = |chars: &[char]| -> String {
                let length = random.below(9);
                let mut pick = || chars[random.below(chars.len() as u64) as usize];
                (0..length).map(|_| pick()).collect()
            };
            let (text, pattern) = (make(&['a', 'é']), make(&['a', 'é', '_', '%']));
            let parts = parse_pattern(&pattern, None).unwrap();
            let chars: Vec<_> = text.chars().collect();
            let expected = is_like_slowly(&chars, &parts);
            assert_eq!(is_like(&text, &parts), expected, "{text} LIKE {pattern}");
            count += u32::from(expected);
        }
        assert!(count > 2000, "{count}");
        // This would take for ever in the obvious way.
        let parts = parse_pattern(&"%a".repeat(50), None).unwrap();
        assert!(!is_like(&format!("{}b", "a".repeat(5000)), &parts));
    }
}
