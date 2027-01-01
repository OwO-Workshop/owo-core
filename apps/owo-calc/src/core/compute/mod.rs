//! Pure compute seam (expanded in Wave 3 with dimensions, units, FX, vectors, stats, plot).

use crate::core::number::Dec128;

/// Seed computed value enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Scalar(Dec128),
}
