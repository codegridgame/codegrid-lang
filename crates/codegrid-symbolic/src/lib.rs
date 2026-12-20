//! Solver-neutral symbolic execution over one concrete CodeGrid VM path.
//!
//! Callers provide a verified program and concrete VM inputs. This crate
//! records path conditions and expressions without choosing an input domain,
//! an expected result, or a solver.

mod execute;
mod expression;

pub use execute::{
    execute_path, validate_supported, CellVisit, CodeChange, PathTermination, SymbolicError,
    SymbolicInvariant, SymbolicOptions, SymbolicOutput, SymbolicPath, SymbolicResourceLimit,
    SymbolicStep,
};
pub use expression::{ArrayExpr, BoolExpr, ByteExpr, ExpressionNode};

#[cfg(test)]
mod tests;
