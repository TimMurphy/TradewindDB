//! Checks and evaluates expressions.

use std::borrow::Cow;
use std::cmp::Ordering;

use crate::decimal::{Decimal, MAX_DIGITS};
use crate::error::{Error, Result};
use crate::number;
use crate::sql::ast::{
    Aggregate, Cast, CompareOp, Expr, Function, Kind, Name, Operator, Subquery, Summary,
};
use crate::time::{Date, Field, Timestamp};
use crate::value::{DataType, Exact, Value};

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
    let mut bound = expr.map_children(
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
    convert_operands(&mut bound, &types);
    convert_subquery(&mut bound, &types);
    convert_results(&mut bound, &types, data_type);
    Ok((bound, data_type))
}

/// Converts a `DECIMAL` that is compared with a `REAL`, so that an index or a hash
/// table can be used to find what is equal after rounding. `types` has those of the
/// operands. Without this, they are compared in the same way.
pub fn convert_operands(expr: &mut Expr<usize>, types: &[ExprType]) {
    let is_real = |place: usize| types[place] == Some(DataType::Real);
    let is_decimal = |place: usize| types[place].is_some_and(number::is_decimal);
    let others: Vec<&mut Expr<usize>> = match expr {
        Expr::Compare(_, left, _) if is_decimal(0) && is_real(1) => {
            return widen_in_place(left, DataType::Real);
        }
        Expr::Compare(_, _, right) => vec![right],
        Expr::Between { low, high, .. } => vec![low, high],
        Expr::In { list, .. } => list.iter_mut().collect(),
        _ => return,
    };
    // The other way around, one operand could be compared with different types.
    if is_real(0) {
        for (other, place) in others.into_iter().zip(1..) {
            if is_decimal(place) {
                widen_in_place(other, DataType::Real);
            }
        }
    }
}

fn widen_in_place(expr: &mut Expr<usize>, data_type: DataType) {
    let operand = std::mem::replace(expr, Expr::Literal(Exact(Value::Null)));
    *expr = widen(operand, data_type);
}

/// Does that for a subquery that gives the values for `IN`.
fn convert_subquery(expr: &mut Expr<usize>, types: &[ExprType]) {
    if let Expr::Subquery(subquery) = expr
        && subquery.kind == Kind::In
        && let (Some(Some(left)), Some(right)) = (types.first(), subquery.query.data_type)
    {
        if *left == DataType::Real && number::is_decimal(right) {
            subquery.as_real = true;
        } else if let Some(operand) = &mut subquery.operand
            && number::is_decimal(*left)
            && right == DataType::Real
        {
            widen_in_place(operand, DataType::Real);
        }
    }
}

/// Gives all results of `CASE` and `COALESCE` the same type. `types` has those of
/// the operands.
fn convert_results(expr: &mut Expr<usize>, types: &[ExprType], common: ExprType) {
    let Some(common) = common else {
        return;
    };
    // Each with the place of its type.
    let results: Vec<(usize, &mut Expr<usize>)> = match expr {
        Expr::Call(Function::Coalesce, arguments) => arguments.iter_mut().enumerate().collect(),
        Expr::Case {
            operand,
            branches,
            otherwise,
        } => {
            let first = usize::from(operand.is_some());
            let last = first + 2 * branches.len();
            let results = branches.iter_mut().enumerate();
            let results = results.map(|(number, (_, result))| (first + 2 * number + 1, result));
            results
                .chain(otherwise.as_deref_mut().map(|result| (last, result)))
                .collect()
        }
        _ => return,
    };
    for (place, result) in results {
        if types[place].is_some_and(|data_type| data_type != common) {
            widen_in_place(result, common);
        }
    }
}

/// Converts the value of an expression to a type that it can be used for.
pub fn widen(operand: Expr<usize>, data_type: DataType) -> Expr<usize> {
    Expr::Cast(Box::new(Cast {
        operand,
        data_type,
        is_explicit: false,
    }))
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
        Expr::Literal(Exact(value)) => value.data_type(),
        Expr::Parameter(_) | Expr::Now(_) | Expr::Default => {
            unreachable!("values have taken their place")
        }
        Expr::Column(_) => unreachable!("only the table knows its type"),
        Expr::Negate(_) => {
            check_number(types[0], "'-'")?;
            types[0].or(Some(DataType::Integer))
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
            let mut result = types[0];
            for ((operator, _), other) in rest.iter().zip(&types[1..]) {
                result = type_of_calculation(*operator, result, *other)?;
            }
            result
        }
        Expr::Subquery(subquery) => match subquery.kind {
            Kind::Exists => boolean,
            Kind::Value => subquery.query.data_type,
            Kind::In => {
                check_comparable(types[0], subquery.query.data_type)?;
                boolean
            }
        },
        Expr::Cast(cast) => {
            if let Some(from) = types[0]
                && !number::can_cast(from, cast.data_type)
            {
                return Err(Error::Type(format!(
                    "{from} can't be converted to {}",
                    cast.data_type
                )));
            }
            Some(cast.data_type)
        }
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

/// The type of what an operator gives for operands of these types.
fn type_of_calculation(operator: Operator, left: ExprType, right: ExprType) -> Result<ExprType> {
    use DataType::{Blob, Date, Integer, Text};
    let user = format!("'{}'", symbol(operator));
    if operator == Operator::Concat {
        // It doesn't mix them.
        let wanted = match left.or(right) {
            Some(Blob) => Blob,
            Some(_) => Text,
            None => return Ok(None),
        };
        check_type(left, wanted, &user)?;
        check_type(right, wanted, &user)?;
        return Ok(Some(wanted));
    }
    // Days can be added to a date, and two dates have a distance in days.
    Ok(match (operator, left, right) {
        (Operator::Subtract, Some(Date), Some(Date)) => Some(Integer),
        (Operator::Add | Operator::Subtract, Some(Date), Some(Integer))
        | (Operator::Add, Some(Date), None)
        | (Operator::Add, Some(Integer) | None, Some(Date)) => Some(Date),
        (Operator::Subtract, None, Some(Date)) => Some(Integer),
        // It is NULL, but would be a date if the other one were.
        (Operator::Add | Operator::Subtract, None, None | Some(Integer))
        | (Operator::Add, Some(Integer), None)
        | (Operator::Subtract, Some(Date), None) => None,
        _ => {
            check_number(left, &user)?;
            check_number(right, &user)?;
            let common = match (left, right) {
                (Some(left), Some(right)) => number::common(left, right),
                (left, right) => left.or(right),
            };
            common.map(without_limits).or(Some(Integer))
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
            check_number(types[0], name)?;
            // It can have more digits than the values.
            let sum = types[0].map(without_limits);
            sum.or(Some(DataType::Integer))
        }
        Summary::Avg => {
            check_number(types[0], name)?;
            let mean = types[0].map(without_limits);
            mean.filter(|mean| number::is_decimal(*mean))
                .or(Some(DataType::Real))
        }
        Summary::Min | Summary::Max => types[0],
    })
}

/// The type of what is calculated from values of a type.
fn without_limits(data_type: DataType) -> DataType {
    match data_type {
        DataType::Decimal(_) => DataType::Decimal(None),
        other => other,
    }
}

fn type_of_call(function: Function, types: &[ExprType]) -> Result<ExprType> {
    let count = types.len();
    let (fits, expected) = match function {
        Function::Coalesce => (count >= 1, "at least one value"),
        Function::Substr => (count == 2 || count == 3, "a text and one or two numbers"),
        Function::Round => (count == 1 || count == 2, "one or two numbers"),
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
            check_number(types[0], name)?;
            types[0].or(Some(DataType::Integer))
        }
        Function::Round => {
            check_number(types[0], name)?;
            if let Some(places) = types.get(1) {
                check_type(*places, DataType::Integer, name)?;
            }
            types[0].map(without_limits).or(Some(DataType::Integer))
        }
        Function::Length | Function::Substr => {
            let data_type = types[0].unwrap_or(DataType::Text);
            if ![DataType::Text, DataType::Blob].contains(&data_type) {
                return Err(Error::Type(format!(
                    "{name} needs TEXT or BLOB, but was given {data_type}"
                )));
            }
            for data_type in &types[1..] {
                check_type(*data_type, DataType::Integer, name)?;
            }
            Some(match function {
                Function::Length => DataType::Integer,
                _ => data_type,
            })
        }
        Function::Lower | Function::Upper => {
            check_type(types[0], DataType::Text, name)?;
            Some(DataType::Text)
        }
        Function::ToTimestamp => {
            check_type(types[0], DataType::Decimal(None), name)?;
            Some(DataType::Timestamp)
        }
        Function::Extract(field) => {
            match types[0] {
                None | Some(DataType::Timestamp) => {}
                Some(DataType::Date) if field.is_of_date() => {}
                Some(DataType::Date) => {
                    return Err(Error::Type(format!("a DATE has no {}", field.name())));
                }
                Some(other) => {
                    return Err(Error::Type(format!(
                        "{name} needs DATE or TIMESTAMP, but was given {other}"
                    )));
                }
            }
            Some(match field.is_exact() {
                true => DataType::Decimal(None),
                false => DataType::Integer,
            })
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

fn check_number(actual: ExprType, user: &str) -> Result<()> {
    match actual {
        Some(actual) if !number::is_number(actual) => Err(Error::Type(format!(
            "{user} needs a number, but was given {actual}"
        ))),
        _ => Ok(()),
    }
}

/// Checks that a value can be used for a type, maybe after [`number::widen`].
pub fn check_type(actual: ExprType, expected: DataType, user: &str) -> Result<()> {
    match actual {
        Some(actual) if !number::can_widen(actual, expected) => Err(Error::Type(format!(
            "{user} needs {expected}, but was given {actual}"
        ))),
        _ => Ok(()),
    }
}

pub fn check_comparable(left: ExprType, right: ExprType) -> Result<()> {
    match (left, right) {
        (Some(left), Some(right)) if number::common(left, right).is_none() => Err(Error::Type(
            format!("{left} can't be compared with {right}"),
        )),
        _ => Ok(()),
    }
}

/// Adds another type to what the results of `what` have in common.
fn unify(common: &mut ExprType, other: ExprType, what: &str) -> Result<()> {
    *common = match (*common, other) {
        (Some(first), Some(other)) => Some(number::common(first, other).ok_or_else(|| {
            Error::Type(format!(
                "the results of {what} are of different types, {first} and {other}"
            ))
        })?),
        (common, other) => common.or(other),
    };
    Ok(())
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
    if let Expr::Calculate(..) = expr
        && let Some(number) = whole(expr, row)
    {
        return Ok(Value::Integer(number));
    }
    value(expr, row, runner).map(Cow::into_owned)
}

/// The value of an expression that only calculates with whole numbers of a row, which is
/// by far the most common kind, and takes much less time like this. Returns `None` for
/// anything else, also for what fails or is `NULL`, which the caller then finds out in the
/// usual way.
fn whole(expr: &Expr<usize>, row: &[Value]) -> Option<i64> {
    match expr {
        Expr::Column(index) => match row.get(*index)? {
            Value::Integer(number) => Some(*number),
            _ => None,
        },
        Expr::Literal(Exact(Value::Integer(number))) => Some(*number),
        Expr::Calculate(first, rest) => {
            let mut result = whole(first, row)?;
            for (operator, operand) in rest {
                let operand = whole(operand, row)?;
                result = match operator {
                    Operator::Add => result.checked_add(operand)?,
                    Operator::Subtract => result.checked_sub(operand)?,
                    Operator::Multiply => result.checked_mul(operand)?,
                    Operator::Divide if operand != 0 => result.checked_div(operand)?,
                    Operator::Remainder if operand != 0 => result.wrapping_rem(operand),
                    _ => return None,
                };
            }
            Some(result)
        }
        _ => None,
    }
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
        Expr::Literal(Exact(value)) => Ok(Cow::Borrowed(value)),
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
        Expr::Cast(cast) => convert(cast, row, runner).map(Cow::Owned),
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
    Ok(match &*value(operand, row, runner)? {
        Value::Integer(i) => {
            let negated = i.checked_neg();
            Value::Integer(negated.ok_or_else(|| out_of_range(format_args!("-({i})")))?)
        }
        Value::Real(r) => Value::Real(0.0 - r),
        Value::Decimal(d) => Value::Decimal(d.negate()),
        _ => Value::Null,
    })
}

fn convert(cast: &Cast<usize>, row: &[Value], runner: &mut dyn Runner) -> Result<Value> {
    let value = evaluate(&cast.operand, row, runner)?;
    match cast.is_explicit {
        true => number::cast(value, cast.data_type),
        false => number::widen(value, cast.data_type),
    }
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
        (Value::Blob(_), Value::Blob(b)) => {
            let Value::Blob(bytes) = left.into_owned() else {
                unreachable!("this was a BLOB before")
            };
            let mut bytes = Vec::from(bytes);
            bytes.extend(b);
            return Ok(Value::Blob(bytes.into()));
        }
        (Value::Null, _) | (_, Value::Null) => return Ok(Value::Null),
        (Value::Real(_), _) | (_, Value::Real(_)) => {
            return calculate_real(operator, to_real(&left)?, to_real(right)?);
        }
        (Value::Date(a), Value::Date(b)) => {
            return Ok(Value::Integer((a.days() - b.days()).into()));
        }
        (Value::Date(date), Value::Integer(days)) | (Value::Integer(days), Value::Date(date)) => {
            return add_days(*date, operator, *days);
        }
        (left, right) => return calculate_decimal(operator, to_decimal(left)?, to_decimal(right)?),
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

/// Adds days to a date or subtracts them.
fn add_days(date: Date, operator: Operator, days: i64) -> Result<Value> {
    let start = i64::from(date.days());
    let end = match operator {
        Operator::Subtract => start.checked_sub(days),
        _ => start.checked_add(days),
    };
    let end = end.and_then(|days| Date::from_days(i32::try_from(days).ok()?));
    end.map(Value::Date)
        .ok_or_else(|| out_of_range(format_args!("{date} {} {days}", symbol(operator))))
}

fn to_real(number: &Value) -> Result<f64> {
    match number::widen(number.clone(), DataType::Real)? {
        Value::Real(real) => Ok(real),
        _ => unreachable!("this is a number"),
    }
}

fn to_decimal(number: &Value) -> Result<Decimal> {
    match number::widen(number.clone(), DataType::Decimal(None))? {
        Value::Decimal(decimal) => Ok(decimal),
        _ => unreachable!("this is an exact number"),
    }
}

fn calculate_decimal(operator: Operator, a: Decimal, b: Decimal) -> Result<Value> {
    let result = match operator {
        Operator::Add => a.add(&b),
        Operator::Subtract => a.subtract(&b),
        Operator::Multiply => a.multiply(&b),
        Operator::Divide | Operator::Remainder if b.digits() == 0 => {
            return Err(Error::Arithmetic(format!("{a} can't be divided by zero")));
        }
        Operator::Divide => a.divide(&b),
        Operator::Remainder => a.remainder(&b),
        Operator::Concat => unreachable!("this is for texts"),
    };
    let error = || {
        let symbol = symbol(operator);
        Error::Arithmetic(format!(
            "{a} {symbol} {b} has more than {MAX_DIGITS} digits"
        ))
    };
    result.map(Value::Decimal).ok_or_else(error)
}

fn calculate_real(operator: Operator, a: f64, b: f64) -> Result<Value> {
    let result = match operator {
        Operator::Add => a + b,
        Operator::Subtract => a - b,
        Operator::Multiply => a * b,
        Operator::Divide | Operator::Remainder if b == 0.0 => {
            return Err(Error::Arithmetic(format!("{a:?} can't be divided by zero")));
        }
        Operator::Divide => a / b,
        Operator::Remainder => a % b,
        Operator::Concat => unreachable!("this is for texts"),
    };
    number::real(result, || format!("{a:?} {} {b:?}", symbol(operator)))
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
        (Function::Abs, [Value::Real(r)]) => Value::Real(r.abs()),
        (Function::Abs, [Value::Decimal(d)]) => Value::Decimal(d.abs()),
        (Function::Round, [_, Value::Null]) => Value::Null,
        (Function::Round, [value, rest @ ..]) => {
            let places = match rest {
                [Value::Integer(places)] => *places,
                _ => 0,
            };
            let rounded = number::round(value, places);
            rounded.ok_or_else(|| out_of_range(format_args!("ROUND({value}, {places})")))?
        }
        (Function::Length, [Value::Text(text)]) => Value::Integer(text.chars().count() as i64),
        (Function::Length, [Value::Blob(bytes)]) => Value::Integer(bytes.len() as i64),
        (Function::ToTimestamp, [seconds]) if **seconds != Value::Null => {
            let micros = to_decimal(seconds)?.multiply(&Decimal::from_integer(1_000_000));
            let time = micros.and_then(|micros| Timestamp::from_micros(micros.to_integer()?));
            let error = || out_of_range(format_args!("TO_TIMESTAMP({seconds})"));
            Value::Timestamp(time.ok_or_else(error)?)
        }
        (Function::Extract(field), [Value::Date(date)]) => extract(field, (*date).into()),
        (Function::Extract(field), [Value::Timestamp(time)]) => extract(field, *time),
        (Function::Lower, [Value::Text(text)]) => Value::Text(text.to_ascii_lowercase()),
        (Function::Upper, [Value::Text(text)]) => Value::Text(text.to_ascii_uppercase()),
        (Function::Substr, values) if values.iter().any(|v| **v == Value::Null) => Value::Null,
        (Function::Substr, [value, Value::Integer(start), rest @ ..]) => {
            let length = match rest {
                [Value::Integer(length)] => Some(*length),
                _ => None,
            };
            if let Some(length @ ..0) = length {
                return Err(Error::Arithmetic(format!(
                    "SUBSTR can't take {length} characters"
                )));
            }
            let (skipped, taken) = part(*start, length);
            match value {
                Value::Text(text) => Value::Text(text.chars().skip(skipped).take(taken).collect()),
                Value::Blob(bytes) => {
                    Value::Blob(bytes.iter().copied().skip(skipped).take(taken).collect())
                }
                _ => Value::Null,
            }
        }
        _ => Value::Null,
    })
}

/// How many characters or bytes to skip and how many to take, to get `length` of
/// them from `start`, or all from there. The first has the number 1. Places before
/// the first count too, but have nothing.
fn part(start: i64, length: Option<i64>) -> (usize, usize) {
    let skipped = usize::try_from(start.saturating_sub(1)).unwrap_or(0);
    let Some(length) = length else {
        return (skipped, usize::MAX);
    };
    let end = start.saturating_add(length);
    let taken = usize::try_from(end.saturating_sub(start.max(1))).unwrap_or(0);
    (skipped, taken)
}

fn extract(field: Field, time: Timestamp) -> Value {
    let value = field.of(time);
    match field.is_exact() {
        true => Value::Decimal(Decimal::new(value.into(), 6).expect("it has up to 19 digits")),
        false => Value::Integer(value),
    }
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
        if let Expr::Compare(op, left, right) = expr
            && let Some(left) = whole(left, row)
            && let Some(right) = whole(right, row)
        {
            return Ok(matches(*op, left.cmp(&right)));
        }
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
