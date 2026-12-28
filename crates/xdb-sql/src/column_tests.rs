//! Conditions that storage can check on the bytes of a row, before it makes values of them.

use std::cmp::Ordering;

use xdb_core::value::{int_float_compare, CompareOp};

/// A condition on one column of a table.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnTest {
    pub column: usize,
    pub check: ColumnCheck,
    /// What a row costs that fails this test and none before it.
    pub steps: u64,
}

/// Collects the tests among the parts of a condition, all of which have to be met.
///
/// A row that fails a test must not cost more than if the parts had been evaluated up to the first
/// one that is not met. That takes a step for each. If a part is no test, it is not known whether it
/// is met, so that the tests after it cost as much as itself.
#[derive(Default)]
pub(crate) struct ColumnTests {
    tests: Vec<ColumnTest>,
    /// The parts up to the first one that is no test, with that one.
    parts: u64,
    has_gap: bool,
}

impl ColumnTests {
    /// Add the next part of the condition.
    pub fn push(&mut self, part: Option<(usize, ColumnCheck)>) {
        self.parts += u64::from(!self.has_gap);
        match part {
            Some((column, check)) => self.tests.push(ColumnTest {
                column,
                check,
                steps: self.parts,
            }),
            None => self.has_gap = true,
        }
    }

    pub fn into_tests(self) -> Vec<ColumnTest> {
        self.tests
    }
}

/// What a column has to be like. `NULL` fails all but [`ColumnCheck::Null`].
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnCheck {
    /// Compares like this with an integer.
    Integer(CompareOp, i64),
    /// Compares like this with a number that is not NaN.
    Real(CompareOp, f64),
    /// Lies between two integers.
    Between(i64, i64),
    /// Compares like this with UTF-8 text, byte by byte.
    Text(CompareOp, Vec<u8>),
    Null,
    NotNull,
}

/// Is it so that `column <op> constant`, if they compare like `order`?
#[inline(always)]
fn holds(op: CompareOp, order: Ordering) -> bool {
    match op {
        CompareOp::Eq | CompareOp::Is => order == Ordering::Equal,
        CompareOp::Ne | CompareOp::IsNot => order != Ordering::Equal,
        CompareOp::Lt => order == Ordering::Less,
        CompareOp::Le => order != Ordering::Greater,
        CompareOp::Gt => order == Ordering::Greater,
        CompareOp::Ge => order != Ordering::Less,
    }
}

impl ColumnCheck {
    #[inline]
    pub fn null(&self) -> bool {
        *self == Self::Null
    }

    /// `None` if only the values can tell.
    #[inline]
    pub fn integer(&self, value: i64) -> Option<bool> {
        match self {
            Self::Integer(op, constant) => Some(holds(*op, value.cmp(constant))),
            Self::Real(op, constant) => Some(holds(*op, int_float_compare(value, *constant))),
            Self::Between(low, high) => Some(*low <= value && value <= *high),
            Self::Text(..) => None,
            Self::Null => Some(false),
            Self::NotNull => Some(true),
        }
    }

    /// `None` if only the values can tell, as for NaN.
    #[inline]
    pub fn real(&self, value: f64) -> Option<bool> {
        if value.is_nan() {
            return None;
        }
        let order = |constant: &i64| int_float_compare(*constant, value).reverse();
        match self {
            Self::Integer(op, constant) => Some(holds(*op, order(constant))),
            Self::Real(op, constant) => Some(holds(*op, value.partial_cmp(constant)?)),
            Self::Between(low, high) => {
                Some(order(low) != Ordering::Less && order(high) != Ordering::Greater)
            }
            Self::Text(..) => None,
            Self::Null => Some(false),
            Self::NotNull => Some(true),
        }
    }

    /// `None` if only the values can tell.
    #[inline]
    pub fn text(&self, value: &[u8]) -> Option<bool> {
        match self {
            Self::Text(op, constant) => Some(holds(*op, value.cmp(constant))),
            Self::Integer(..) | Self::Real(..) | Self::Between(..) => None,
            Self::Null => Some(false),
            Self::NotNull => Some(true),
        }
    }
}
