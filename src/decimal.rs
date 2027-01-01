//! Exact numbers with digits after the point.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

use crate::error::{Error, Result};

/// How many digits a [`Decimal`] can have.
pub const MAX_DIGITS: u8 = 38;

/// The first number that has more digits.
const END: i128 = power(MAX_DIGITS);

/// An exact number with up to 38 digits, of which any number can be after the
/// point.
///
/// Numbers are equal if they have the same value, even if one of them has more
/// zeros at the end.
///
/// ```
/// use tradewinddb::Decimal;
///
/// let price: Decimal = "12.50".parse()?;
/// assert_eq!((price.digits(), price.scale()), (1250, 2));
/// assert_eq!(price.to_string(), "12.50");
/// assert_eq!(Some(price), Decimal::new(125, 1));
/// # Ok::<(), tradewinddb::Error>(())
/// ```
#[derive(Clone)]
pub struct Decimal(Parts);

/// All digits as one number, and the scale. Most numbers have few digits. Without
/// the box for the others, each [`Value`](crate::Value) would be larger, and all
/// queries slower.
#[derive(Clone)]
enum Parts {
    Small(i64, u8),
    Large(Box<(i128, u8)>),
}

/// 10 to the power of `exponent`, which is at most 38.
const fn power(exponent: u8) -> i128 {
    10i128.pow(exponent as u32)
}

/// Divides, and rounds halves away from zero.
fn divide_rounded(a: i128, b: i128) -> i128 {
    let (whole, rest) = (a / b, a % b);
    // Twice the rest could be too large.
    match rest.unsigned_abs() >= b.unsigned_abs() - rest.unsigned_abs() {
        true => whole + a.signum() * b.signum(),
        false => whole,
    }
}

/// How many digits a number has. 0 has none.
fn count_digits(number: i128) -> i32 {
    match number.unsigned_abs() {
        0 => 0,
        number => number.ilog10() as i32 + 1,
    }
}

impl Decimal {
    /// The number `digits` divided by 10 to the power of `scale`. Returns `None` if
    /// there are more than 38 digits, before or after the point or in all.
    pub fn new(digits: i128, scale: u8) -> Option<Decimal> {
        let fits = scale <= MAX_DIGITS && digits > -END && digits < END;
        fits.then(|| {
            Decimal(match i64::try_from(digits) {
                Ok(digits) => Parts::Small(digits, scale),
                Err(_) => Parts::Large(Box::new((digits, scale))),
            })
        })
    }

    /// The number without its point.
    pub fn digits(&self) -> i128 {
        match &self.0 {
            Parts::Small(digits, _) => (*digits).into(),
            Parts::Large(parts) => parts.0,
        }
    }

    /// How many of the digits are after the point.
    pub fn scale(&self) -> u8 {
        match &self.0 {
            Parts::Small(_, scale) => *scale,
            Parts::Large(parts) => parts.1,
        }
    }

    pub(crate) fn from_integer(integer: i64) -> Decimal {
        Decimal(Parts::Small(integer, 0))
    }

    /// The same number with other digits.
    fn with_digits(&self, digits: i128) -> Decimal {
        Decimal::new(digits, self.scale()).expect("it has no more digits than before")
    }

    /// The same number with at least this many digits after the point.
    fn extend(&self, scale: u8) -> Option<Decimal> {
        let Some(more) = scale.checked_sub(self.scale()) else {
            return Some(self.clone());
        };
        let digits = self.digits().checked_mul(power(more))?;
        Decimal::new(digits, scale)
    }

    /// Takes away zeros at the end, as long as there are more digits after the
    /// point than `scale`.
    fn trim(&self, scale: u8) -> Decimal {
        let (mut digits, mut left) = (self.digits(), self.scale());
        while left > scale && digits % 10 == 0 {
            digits /= 10;
            left -= 1;
        }
        Decimal::new(digits, left).expect("it has no more digits than before")
    }

    /// The whole part, and the rest with 38 digits after the point.
    fn split(&self) -> (i128, i128) {
        let (digits, unit) = (self.digits(), power(self.scale()));
        (
            digits / unit,
            digits % unit * power(MAX_DIGITS - self.scale()),
        )
    }

    /// Rounds to this many digits after the point, or adds zeros until there are so
    /// many. A negative number rounds to tens, hundreds and so on.
    pub(crate) fn round(&self, scale: i64) -> Option<Decimal> {
        let new = scale.max(0).min(MAX_DIGITS.into()) as u8;
        let Ok(less) = u8::try_from(i64::from(self.scale()).saturating_sub(scale)) else {
            return match scale < 0 {
                true => Decimal::new(0, 0),
                false => self.extend(new),
            };
        };
        if less > MAX_DIGITS {
            return Decimal::new(0, new);
        }
        let digits = divide_rounded(self.digits(), power(less));
        match u8::try_from(-scale) {
            Ok(tens) => Decimal::new(digits.checked_mul(power(tens))?, 0),
            Err(_) => Decimal::new(digits, new),
        }
    }

    /// The largest number with this many digits after the point that isn't larger,
    /// if it is not too long. Also returns whether it is the same.
    pub(crate) fn floor(&self, scale: u8) -> Option<(Decimal, bool)> {
        if scale >= self.scale() {
            return self.extend(scale).map(|number| (number, true));
        }
        let unit = power(self.scale() - scale);
        let digits = self.digits();
        let floor = Decimal::new(digits.div_euclid(unit), scale)?;
        Some((floor, digits.rem_euclid(unit) == 0))
    }

    /// Whether the number has no more than this many digits.
    pub(crate) fn has_digits(&self, count: u8) -> bool {
        self.digits().unsigned_abs() < power(count).unsigned_abs()
    }

    /// The nearest whole number.
    pub(crate) fn to_integer(&self) -> Option<i64> {
        i64::try_from(divide_rounded(self.digits(), power(self.scale()))).ok()
    }

    pub(crate) fn is_whole(&self) -> bool {
        self.digits() % power(self.scale()) == 0
    }

    /// The nearest floating-point number.
    pub(crate) fn to_real(&self) -> f64 {
        // Both numbers are exact then, so only the division rounds.
        if self.digits().unsigned_abs() < 1 << 53 && self.scale() <= 22 {
            return self.digits() as f64 / 10f64.powi(self.scale().into());
        }
        let text = format!("{}e-{}", self.digits(), self.scale());
        text.parse().expect("this is a number")
    }

    /// Reads a number, which can have an exponent. What is too small is rounded.
    /// Also returns whether that wasn't necessary.
    pub(crate) fn parse(text: &str) -> Option<(Decimal, bool)> {
        Decimal::parse_rounded(text, MAX_DIGITS)
    }

    /// The same, but with at most `most` digits after the point.
    pub(crate) fn parse_rounded(text: &str, most: u8) -> Option<(Decimal, bool)> {
        let (number, exponent) = match text.split_once(['e', 'E']) {
            Some((number, exponent)) => (number, exponent.parse::<i32>().ok()?),
            None => (text, 0),
        };
        let (negative, number) = match number.as_bytes().first()? {
            b'-' => (true, &number[1..]),
            b'+' => (false, &number[1..]),
            _ => (false, number),
        };
        let (whole, rest) = number.split_once('.').unwrap_or((number, ""));
        let all = || whole.bytes().chain(rest.bytes());
        if all().next().is_none() || !all().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let mut digits: i128 = 0;
        // How many digits the number has after the point, or zeros before it if
        // this is negative.
        let mut scale = (rest.len() as i64).saturating_sub(exponent.into());
        let (mut left, mut next, mut is_exact) = (all().count(), None, true);
        for byte in all() {
            let digit = i128::from(byte - b'0');
            let is_full = digits >= END / 10;
            // No digit after this one can be kept.
            if next.is_some() || is_full || scale - left as i64 >= most.into() {
                is_exact = is_exact && digit == 0;
                next = next.or(Some(digit));
            } else {
                digits = digits * 10 + digit;
                left -= 1;
            }
        }
        scale -= left as i64;
        digits += i128::from(next.is_some_and(|digit| digit >= 5));
        if digits == 0 {
            scale = scale.max(0);
        }
        if let Ok(zeros) = u8::try_from(-scale)
            && zeros > 0
        {
            if zeros > MAX_DIGITS {
                return None;
            }
            digits = digits.checked_mul(power(zeros))?;
            scale = 0;
        }
        let digits = if negative { -digits } else { digits };
        // Rounding can have made one digit more.
        let number = match u8::try_from(scale) {
            Ok(scale) if scale <= most => Decimal::new(digits, scale)
                .or_else(|| Decimal::new(divide_rounded(digits, 10), scale.checked_sub(1)?)),
            Ok(scale) => {
                // There can be more zeros after the point than fit.
                let less = scale - most;
                is_exact = false;
                let digits = match less {
                    ..=MAX_DIGITS => divide_rounded(digits, power(less)),
                    _ => 0,
                };
                Decimal::new(digits, most)
            }
            Err(_) if scale > 0 => {
                is_exact = is_exact && digits == 0;
                Decimal::new(0, most)
            }
            Err(_) => None,
        };
        number.map(|number| (number, is_exact))
    }

    pub(crate) fn negate(&self) -> Decimal {
        self.with_digits(-self.digits())
    }

    pub(crate) fn abs(&self) -> Decimal {
        self.with_digits(self.digits().abs())
    }

    /// Gives both numbers as many digits after the point as the longer one has, if
    /// that isn't too many.
    fn align(&self, other: &Decimal) -> Option<(i128, i128, u8)> {
        let scale = self.scale().max(other.scale());
        let (a, b) = (self.extend(scale)?, other.extend(scale)?);
        Some((a.digits(), b.digits(), scale))
    }

    /// These return `None` if the result has too many digits.
    pub(crate) fn add(&self, other: &Decimal) -> Option<Decimal> {
        let mut sum = Sum::new(self.clone());
        sum.add(other);
        sum.finish()
    }

    /// Does that if it is easy.
    fn add_quickly(&self, other: &Decimal) -> Option<Decimal> {
        let (a, b, scale) = self.align(other)?;
        Decimal::new(a.checked_add(b)?, scale)
    }

    pub(crate) fn subtract(&self, other: &Decimal) -> Option<Decimal> {
        self.add(&other.negate())
    }

    pub(crate) fn multiply(&self, other: &Decimal) -> Option<Decimal> {
        let (a, b) = (self.digits(), other.digits());
        let scale = self.scale() + other.scale();
        let product = a.checked_mul(b);
        if let Some(product) = product.and_then(|product| Decimal::new(product, scale)) {
            return Some(product);
        }
        // There can be zeros at the end that can be left out. Until then, the product
        // is in parts of 19 digits.
        let sign = if a.signum() * b.signum() < 0 { "-" } else { "" };
        let [a, b] = [a, b].map(i128::unsigned_abs);
        let (a, b) = ((a / PART, a % PART), (b / PART, b % PART));
        let low = a.1 * b.1;
        let middle = a.0 * b.1 + a.1 * b.0 + low / PART;
        let high = a.0 * b.0 + middle / PART;
        let (middle, low) = (middle % PART, low % PART);
        let product = Decimal::parse(&format!("{sign}{high}{middle:019}{low:019}e-{scale}"));
        product.and_then(|(product, is_exact)| is_exact.then(|| product.trim(0)))
    }

    /// The divisor can't be zero. The result is rounded to 16 digits, or to as many
    /// after the point as one of the numbers has if that is more and they fit. Zeros
    /// after those are left out.
    pub(crate) fn divide(&self, other: &Decimal) -> Option<Decimal> {
        let (a, b) = (self.digits(), other.digits());
        let least = self.scale().max(other.scale());
        // How many digits the result has before the point, or one less. It is
        // negative if there are zeros right after that.
        let whole = count_digits(a) - i32::from(self.scale());
        let whole = whole - (count_digits(b) - i32::from(other.scale()));
        let most = i32::from(MAX_DIGITS);
        let scale = (16 - whole).clamp(least.into(), most);
        let scale = scale.min(most - whole).max(0) as u8;
        let divide = |scale: u8| {
            // So many digits come after what the division of the digits gives.
            let more = i32::from(scale) - i32::from(self.scale()) + i32::from(other.scale());
            let more = u8::try_from(more).ok()?;
            let divided = match power_or_none(more).and_then(|power| a.checked_mul(power)) {
                Some(a) => divide_rounded(a, b),
                None => divide_slowly(a, b, more)?,
            };
            Decimal::new(divided, scale)
        };
        let divided = divide(scale).or_else(|| divide(scale.checked_sub(1)?));
        divided.map(|number| number.trim(least))
    }

    /// What is left after a division without digits after the point. It has the
    /// sign of the first number.
    pub(crate) fn remainder(&self, other: &Decimal) -> Option<Decimal> {
        if let Some((a, b, scale)) = self.align(other) {
            return Decimal::new(a % b, scale);
        }
        let Some(more) = other.scale().checked_sub(self.scale()) else {
            // The other number is the one that gets too long, so it is larger.
            return Some(self.clone());
        };
        let (a, b) = (self.digits(), other.digits().unsigned_abs());
        let mut rest = a.unsigned_abs() % b;
        for _ in 0..more {
            rest = next_digit(rest, b).1;
        }
        Decimal::new(a.signum() * rest as i128, other.scale())
    }
}

/// An exact sum of any number of decimals.
pub(crate) struct Sum {
    sum: Decimal,
    /// What didn't fit in `sum`, as the digits of a number with 38 of them after
    /// the point, in parts of 19. Each part has a sign, and can be larger.
    rest: Option<Box<[i128; 4]>>,
    /// The most digits that a number had after the point.
    scale: u8,
}

/// What a part of 19 digits can't reach.
const PART: u128 = power(19).unsigned_abs();

impl Sum {
    pub(crate) fn new(number: Decimal) -> Sum {
        Sum {
            scale: number.scale(),
            sum: number,
            rest: None,
        }
    }

    pub(crate) fn add(&mut self, number: &Decimal) {
        self.scale = self.scale.max(number.scale());
        match self.sum.add_quickly(number) {
            Some(sum) => self.sum = sum,
            None => {
                self.move_to_rest();
                self.sum = number.clone();
            }
        }
    }

    fn move_to_rest(&mut self) -> &mut [i128; 4] {
        let rest = self.rest.get_or_insert_default();
        let ((whole, after), part) = (self.sum.split(), power(19));
        let parts = [whole / part, whole % part, after / part, after % part];
        for (sum, part) in rest.iter_mut().zip(parts) {
            *sum += part;
        }
        rest
    }

    /// Returns `None` if the sum has too many digits.
    pub(crate) fn finish(mut self) -> Option<Decimal> {
        if self.rest.is_none() {
            return Some(self.sum);
        }
        let mut parts = *self.move_to_rest();
        let carry = |parts: &mut [i128; 4]| {
            for place in (1..4).rev() {
                parts[place - 1] += parts[place].div_euclid(power(19));
                parts[place] = parts[place].rem_euclid(power(19));
            }
        };
        carry(&mut parts);
        let mut sign = "";
        if parts[0] < 0 {
            sign = "-";
            parts = parts.map(|part| -part);
            carry(&mut parts);
        }
        let [a, b, c, d] = parts;
        let (sum, is_exact) = Decimal::parse(&format!("{sign}{a}{b:019}.{c:019}{d:019}"))?;
        is_exact.then(|| sum.trim(self.scale))
    }
}

/// Goes on with a division: the next digit after the point, and what is left then.
/// Ten times the rest could be too large, but two can be added.
fn next_digit(rest: u128, divisor: u128) -> (u128, u128) {
    let (mut digit, mut sum) = (0, 0);
    for _ in 0..10 {
        sum += rest;
        if sum >= divisor {
            sum -= divisor;
            digit += 1;
        }
    }
    (digit, sum)
}

fn power_or_none(exponent: u8) -> Option<i128> {
    (exponent <= MAX_DIGITS).then(|| power(exponent))
}

/// Divides like [`divide_rounded`], after adding `zeros` to `a`, which then can
/// be larger than an `i128`.
fn divide_slowly(a: i128, b: i128, zeros: u8) -> Option<i128> {
    let negative = a.signum() * b.signum() < 0;
    let (a, b) = (a.unsigned_abs(), b.unsigned_abs());
    let (mut result, mut rest) = (a / b, a % b);
    for _ in 0..zeros {
        let digit;
        (digit, rest) = next_digit(rest, b);
        result = result.checked_mul(10)?.checked_add(digit)?;
    }
    result += u128::from(rest >= b - rest);
    let result = i128::try_from(result).ok()?;
    Some(if negative { -result } else { result })
}

impl Ord for Decimal {
    fn cmp(&self, other: &Decimal) -> Ordering {
        // This is quick, and nearly always enough.
        if let (Parts::Small(a, scale), Parts::Small(b, other)) = (&self.0, &other.0)
            && scale == other
        {
            return a.cmp(b);
        }
        match self.scale() == other.scale() {
            true => self.digits().cmp(&other.digits()),
            false => self.split().cmp(&other.split()),
        }
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Decimal) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Decimal {
    fn eq(&self, other: &Decimal) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Decimal {}

impl Hash for Decimal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let trimmed = self.trim(0);
        (trimmed.digits(), trimmed.scale()).hash(state);
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (digits, scale) = (self.digits(), usize::from(self.scale()));
        if scale == 0 {
            return write!(f, "{digits}");
        }
        let (sign, digits) = (if digits < 0 { "-" } else { "" }, digits.unsigned_abs());
        let unit = power(self.scale()).unsigned_abs();
        write!(f, "{sign}{}.{:0scale$}", digits / unit, digits % unit)
    }
}

impl fmt::Debug for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

/// Reads digits with a point and a sign, and also an exponent as in `1.5e3`. Fails
/// if the number has more than 38 digits, rather than to round it.
impl FromStr for Decimal {
    type Err = Error;

    fn from_str(text: &str) -> Result<Decimal> {
        match Decimal::parse(text) {
            Some((number, true)) => Ok(number),
            _ => Err(Error::Type(format!("{text:?} is not a DECIMAL"))),
        }
    }
}

macro_rules! from_integers {
    ($($integer:ty)*) => {$(
        impl From<$integer> for Decimal {
            fn from(value: $integer) -> Decimal {
                Decimal::new(value.into(), 0).expect("it has up to 20 digits")
            }
        }
    )*};
}

from_integers!(i8 i16 i32 i64 u8 u16 u32 u64);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Random;

    fn decimal(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    /// Any length is as likely as any other.
    fn random(random: &mut Random, most: u64) -> Decimal {
        let count = random.below(most + 1) as u8;
        let all = u128::from(random.below(u64::MAX)) << 64 | u128::from(random.below(u64::MAX));
        let digits = (all % power(count).unsigned_abs()) as i128;
        let digits = if random.below(2) == 0 {
            digits
        } else {
            -digits
        };
        Decimal::new(digits, random.below(most + 1) as u8).unwrap()
    }

    #[test]
    fn calculations_have_exact_results() {
        for (a, op, b, expected) in [
            ("1.5", '+', "2.25", "3.75"),
            ("1.50", '-', "1.5", "0.00"),
            ("-1.5", '*', "0.20", "-0.300"),
            ("1", '/', "3", "0.3333333333333333"),
            ("2", '/', "3", "0.6666666666666667"),
            ("10", '/', "4.0", "2.5"),
            ("200", '/', "-3.000", "-66.66666666666667"),
            ("1", '/', "800", "0.00125"),
            ("1.00", '/', "4", "0.25"),
            ("0", '/', "4.000", "0.000"),
            ("7.5", '%', "-2", "1.5"),
            ("-7.5", '%', "2", "-1.5"),
            (
                "99999999999999999999999999999999999999",
                '-',
                "1",
                "99999999999999999999999999999999999998",
            ),
            (
                "99999999999999999999999999999999999999",
                '/',
                "99999999999999999999999999999999999998",
                "1",
            ),
            ("99999999999999999999999999999999999999", '+', "1.000", ""),
            (
                "9999999999999999999999999999999999999.0",
                '+',
                "1.00",
                "10000000000000000000000000000000000000",
            ),
            (
                "99999999999999999999999999999999999.999",
                '-',
                "-99999999999999999999999999999999999.991",
                "199999999999999999999999999999999999.99",
            ),
            (
                "-1000000000000000000",
                '+',
                "0.00000000000000000001",
                "-999999999999999999.99999999999999999999",
            ),
            (
                "10000000000000000000.000000000000000000",
                '-',
                "10000000000000000000.00000000000000000",
                "0.000000000000000000",
            ),
            (
                "-274877906944",
                '*',
                "3637978807091712951660156.25",
                "-1000000000000000000000000000000000000",
            ),
            (
                "1",
                '/',
                "0.00000000000000000001",
                "100000000000000000000.00000000000000000",
            ),
            (
                "99999999999999999999999999999999999999",
                '/',
                "1.0",
                "99999999999999999999999999999999999999",
            ),
            (
                "-99999999999999999999999999999999999999",
                '%',
                "0.07",
                "-0.02",
            ),
            (
                "0.07",
                '%',
                "99999999999999999999999999999999999999",
                "0.07",
            ),
            ("99999999999999999999999999999999999999", '+', "0.1", ""),
            ("10000000000000000000", '*', "10000000000000000000", ""),
            ("99999999999999999999999999999999999999", '/', "0.1", ""),
        ] {
            let (x, y) = (decimal(a), decimal(b));
            let result = match op {
                '+' => x.add(&y),
                '-' => x.subtract(&y),
                '*' => x.multiply(&y),
                '/' => x.divide(&y),
                _ => x.remainder(&y),
            };
            let result = result.map_or(String::new(), |result| result.to_string());
            assert_eq!(result, expected, "{a} {op} {b}");
        }
    }

    /// Small enough numbers can be compared with calculations on integers.
    #[test]
    fn random_calculations_agree_with_integers() {
        let mut random = Random::new(1);
        for _ in 0..50_000 {
            let (a, b) = (self::random(&mut random, 9), self::random(&mut random, 9));
            // Both as multiples of 10^-9.
            let [x, y] = [&a, &b].map(|n| n.digits() * power(9 - n.scale()));
            let same = |number: Decimal, billionths: i128| {
                assert!(number.scale() <= 18);
                number.digits() * power(18 - number.scale()) == billionths * power(9)
            };
            assert_eq!((a.cmp(&b), a == b), (x.cmp(&y), x == y), "{a}, {b}");
            assert!(same(a.add(&b).unwrap(), x + y), "{a}, {b}");
            assert!(same(a.subtract(&b).unwrap(), x - y));
            let product = a.multiply(&b).unwrap();
            assert_eq!(product.digits() * power(18 - product.scale()), x * y);
            if y == 0 {
                continue;
            }
            assert!(same(a.remainder(&b).unwrap(), x % y));
            let quotient = a.divide(&b).unwrap();
            // It is the nearest number with so many digits.
            let scale = quotient.scale().max(a.scale()).max(b.scale());
            let quotient = quotient.extend(scale).unwrap();
            let exact = scale == quotient.trim(0).scale();
            let error = divide_slowly(x, y, scale).unwrap() - quotient.digits();
            assert!(error == 0, "{a} / {b} = {quotient}, {exact}");
            assert!(quotient.digits() == 0 && x == 0 || count_digits(quotient.digits()) > 0);
        }
    }

    /// The order never makes a difference.
    #[test]
    fn sums_are_exact() {
        let mut random = Random::new(4);
        let mut too_long = 0;
        for _ in 0..5_000 {
            let mut numbers: Vec<_> = (0..6).map(|_| self::random(&mut random, 38)).collect();
            let total = |numbers: &[Decimal]| {
                let mut sum = Sum::new(numbers[0].clone());
                numbers[1..].iter().for_each(|number| sum.add(number));
                sum.finish()
            };
            let expected = total(&numbers[..3]);
            too_long += i32::from(expected.is_none());
            // The others add up to nothing.
            for place in 3..6 {
                numbers.push(numbers[place].negate());
            }
            for _ in 0..3 {
                for place in 1..9 {
                    numbers.swap(place, random.below(place as u64 + 1) as usize);
                }
                assert_eq!(total(&numbers), expected, "{numbers:?}");
            }
        }
        assert!((500..4_500).contains(&too_long), "{too_long}");
    }

    #[test]
    fn both_ways_to_divide_agree() {
        let mut random = Random::new(2);
        for _ in 0..50_000 {
            let [a, b] = [(); 2].map(|()| self::random(&mut random, 19).digits());
            let zeros = random.below(19) as u8;
            if b != 0 {
                let expected = divide_rounded(a * power(zeros), b);
                assert_eq!(
                    divide_slowly(a, b, zeros),
                    Some(expected),
                    "{a}, {b}, {zeros}"
                );
            }
        }
    }

    #[test]
    fn numbers_survive_as_texts() {
        let mut random = Random::new(3);
        for _ in 0..50_000 {
            let number = self::random(&mut random, 38);
            let text = number.to_string();
            let read = decimal(&text);
            assert_eq!(
                (read.digits(), read.scale()),
                (number.digits(), number.scale()),
                "{text}"
            );
            let shifted = decimal(&format!("{}e-{}", number.digits(), number.scale()));
            assert_eq!(
                (shifted.digits(), shifted.scale()),
                (number.digits(), number.scale())
            );
            // The way that is shorter gives the same as the precise one.
            let real: f64 = text.parse().unwrap();
            assert_eq!(number.to_real().to_bits(), (real + 0.0).to_bits(), "{text}");
        }
        for (text, expected, exact) in [
            ("1e3", "1000", true),
            ("1.25e1", "12.5", true),
            ("-.5", "-0.5", true),
            ("+5.", "5", true),
            ("0e99", "0", true),
            ("1e-38", "0.00000000000000000000000000000000000001", true),
            ("5e-39", "0.00000000000000000000000000000000000001", false),
            ("4e-39", "0.00000000000000000000000000000000000000", false),
            ("1e-500", "0.00000000000000000000000000000000000000", false),
            (
                "0.99999999999999999999999999999999999999",
                "0.99999999999999999999999999999999999999",
                true,
            ),
            (
                "9.99999999999999999999999999999999999996",
                "10.000000000000000000000000000000000000",
                false,
            ),
            ("00000000000000000000000000000000000000000000001", "1", true),
            (
                "1.000000000000000000000000000000000000000000",
                "1.0000000000000000000000000000000000000",
                true,
            ),
        ] {
            let (number, is_exact) = Decimal::parse(text).unwrap();
            assert_eq!(
                (&number.to_string()[..], is_exact),
                (expected, exact),
                "{text}"
            );
            assert_eq!(text.parse::<Decimal>().is_ok(), exact);
        }
        for (text, most, expected) in [
            ("0.4999999999999999999999999999999999999999", 0, "0"),
            ("1.45", 1, "1.5"),
            ("99.96", 1, "100.0"),
            ("4.9e-38", 37, "0.0000000000000000000000000000000000000"),
            ("7e-5", 2, "0.00"),
            ("95e-4", 2, "0.01"),
        ] {
            let (number, is_exact) = Decimal::parse_rounded(text, most).unwrap();
            assert_eq!((&number.to_string()[..], is_exact), (expected, false));
        }
        for text in [
            "",
            "-",
            ".",
            "e5",
            "1e",
            "1e38",
            "1 ",
            "--1",
            "1.2.3",
            "1e99999999999",
            "\u{e9}",
        ] {
            assert!(Decimal::parse(text).is_none(), "{text}");
        }
        let long = format!("{}.5", "9".repeat(38));
        assert!(Decimal::parse(&long).is_none());
    }

    #[test]
    fn rounding() {
        for (text, scale, expected) in [
            ("2.5", 0, "3"),
            ("-2.5", 0, "-3"),
            ("2.45", 1, "2.5"),
            ("2.449", 1, "2.4"),
            ("2.4", 3, "2.400"),
            ("1250", -2, "1300"),
            ("-1249.9", -2, "-1200"),
            ("60", -2, "100"),
            ("60", -3, "0"),
            ("60", i64::MIN, "0"),
            ("60.5", -38, "0"),
        ] {
            let rounded = decimal(text).round(scale).unwrap();
            assert_eq!(rounded.to_string(), expected, "{text}, {scale}");
        }
        assert!(decimal(&"9".repeat(38)).round(1).is_none());
        assert!(decimal(&"9".repeat(38)).round(-1).is_none());
        for (text, scale, expected, is_same) in [
            ("2.59", 1, "2.5", false),
            ("-2.51", 1, "-2.6", false),
            ("2.50", 1, "2.5", true),
            ("2", 2, "2.00", true),
        ] {
            let (floor, same) = decimal(text).floor(scale).unwrap();
            assert_eq!((&floor.to_string()[..], same), (expected, is_same));
        }
    }
}
