//! Checks and evaluates expressions.

use std::cmp::Ordering;

use crate::error::{Error, Result};
use crate::sql::ast::{CompareOp, Expr};
use crate::value::{DataType, Value};

/// An expression's type, or `None` if it is always `NULL`.
type ExprType = Option<DataType>;

/// Resolves the column names in an expression with `resolve`, which returns a
/// column's index and type, and checks that every operand's type is right.
pub fn bind(
    expr: Expr,
    resolve: &impl Fn(&str) -> Result<(usize, DataType)>,
) -> Result<(Expr<usize>, ExprType)> {
    let boolean = Some(DataType::Boolean);
    let bind_terms = |terms: Vec<Expr>, operator| {
        terms
            .into_iter()
            .map(|term| bind_as(term, DataType::Boolean, operator, resolve))
            .collect::<Result<Vec<_>>>()
    };
    Ok(match expr {
        Expr::Literal(value) => {
            let data_type = value.data_type();
            (Expr::Literal(value), data_type)
        }
        Expr::Column(name) => {
            let (index, data_type) = resolve(&name)?;
            (Expr::Column(index), Some(data_type))
        }
        Expr::Negate(operand) => {
            let operand = bind_as(*operand, DataType::Integer, "'-'", resolve)?;
            (Expr::Negate(Box::new(operand)), Some(DataType::Integer))
        }
        Expr::Not(operand) => {
            let operand = bind_as(*operand, DataType::Boolean, "NOT", resolve)?;
            (Expr::Not(Box::new(operand)), boolean)
        }
        Expr::IsNull { operand, negated } => {
            let operand = Box::new(bind(*operand, resolve)?.0);
            (Expr::IsNull { operand, negated }, boolean)
        }
        Expr::Compare(op, left, right) => {
            let (left, left_type) = bind(*left, resolve)?;
            let (right, right_type) = bind(*right, resolve)?;
            if let (Some(l), Some(r)) = (left_type, right_type)
                && l != r
            {
                return Err(Error::Type(format!("{l} can't be compared with {r}")));
            }
            (Expr::Compare(op, Box::new(left), Box::new(right)), boolean)
        }
        Expr::And(terms) => (Expr::And(bind_terms(terms, "AND")?), boolean),
        Expr::Or(terms) => (Expr::Or(bind_terms(terms, "OR")?), boolean),
    })
}

/// Binds an expression that has to be of type `expected`, or `NULL`. `user`
/// names what needs it, for the error message.
pub fn bind_as(
    expr: Expr,
    expected: DataType,
    user: &str,
    resolve: &impl Fn(&str) -> Result<(usize, DataType)>,
) -> Result<Expr<usize>> {
    let (expr, actual) = bind(expr, resolve)?;
    match actual {
        Some(actual) if actual != expected => Err(Error::Type(format!(
            "{user} needs {expected}, but was given {actual}"
        ))),
        _ => Ok(expr),
    }
}

/// Evaluates a bound expression for a row, which must have the columns that
/// the expression was bound to.
pub fn evaluate(expr: &Expr<usize>, row: &[Value]) -> Result<Value> {
    Ok(match expr {
        Expr::Literal(value) => value.clone(),
        Expr::Column(index) => row[*index].clone(),
        Expr::Negate(operand) => match evaluate(operand, row)? {
            Value::Integer(i) => Value::Integer(
                i.checked_neg()
                    .ok_or_else(|| Error::Limit(format!("-({i}) is out of range")))?,
            ),
            _ => Value::Null,
        },
        Expr::IsNull { operand, negated } => {
            let is_null = evaluate(operand, row)? == Value::Null;
            Value::Boolean(is_null != *negated)
        }
        Expr::Compare(op, left, right) => {
            let ordering = evaluate(left, row)?.sql_cmp(&evaluate(right, row)?);
            from_truth(ordering.map(|o| matches(*op, o)))
        }
        Expr::Not(operand) => from_truth(truth(operand, row)?.map(|b| !b)),
        Expr::And(terms) => from_truth(chain(terms, row, false)?),
        Expr::Or(terms) => from_truth(chain(terms, row, true)?),
    })
}

/// Evaluates a condition. `None` stands for unknown.
pub fn truth(expr: &Expr<usize>, row: &[Value]) -> Result<Option<bool>> {
    Ok(match evaluate(expr, row)? {
        Value::Boolean(b) => Some(b),
        _ => None,
    })
}

fn from_truth(truth: Option<bool>) -> Value {
    truth.map_or(Value::Null, Value::Boolean)
}

/// Evaluates AND or OR. One term equal to `decisive` (false for AND, true for
/// OR) settles the result; otherwise one unknown term makes it unknown.
fn chain(terms: &[Expr<usize>], row: &[Value], decisive: bool) -> Result<Option<bool>> {
    let mut result = Some(!decisive);
    for term in terms {
        match truth(term, row)? {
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
