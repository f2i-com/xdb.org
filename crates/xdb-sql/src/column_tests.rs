//! Conditions that storage can check on the bytes of a row, before it makes values of them.

use std::cmp::Ordering;

use xdb_core::value::CompareOp;

/// A condition on one column of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnTest {
    pub column: usize,
    pub check: ColumnCheck,
}

/// What a column has to be like. `NULL` fails all but [`ColumnCheck::Null`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnCheck {
    /// Compares like this with an integer.
    Integer(CompareOp, i64),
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
            Self::Between(low, high) => Some(*low <= value && value <= *high),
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
            Self::Integer(..) | Self::Between(..) => None,
            Self::Null => Some(false),
            Self::NotNull => Some(true),
        }
    }
}
