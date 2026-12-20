use std::collections::BTreeMap;

use crate::SymbolicError;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ByteExpr(u32);

impl ByteExpr {
    pub const fn index(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct BoolExpr(u32);

impl BoolExpr {
    pub const fn index(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ArrayExpr(u32);

impl ArrayExpr {
    pub const fn index(self) -> u32 {
        self.0
    }
}

/// One node in a post-order, solver-neutral expression arena.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ExpressionNode {
    Input {
        index: u32,
    },
    ByteConstant {
        value: u8,
    },
    BoolConstant {
        value: bool,
    },
    Add {
        left: ByteExpr,
        right: ByteExpr,
    },
    Subtract {
        left: ByteExpr,
        right: ByteExpr,
    },
    Nand {
        left: ByteExpr,
        right: ByteExpr,
    },
    ShiftLeft {
        value: ByteExpr,
        amount: ByteExpr,
    },
    LogicalShiftRight {
        value: ByteExpr,
        amount: ByteExpr,
    },
    Equal {
        left: ByteExpr,
        right: ByteExpr,
    },
    UnsignedLessThan {
        left: ByteExpr,
        right: ByteExpr,
    },
    UnsignedGreaterThan {
        left: ByteExpr,
        right: ByteExpr,
    },
    BitSet {
        value: ByteExpr,
        bit: u8,
    },
    Not {
        value: BoolExpr,
    },
    And {
        values: Vec<BoolExpr>,
    },
    Or {
        values: Vec<BoolExpr>,
    },
    IfThenElse {
        condition: BoolExpr,
        then_value: ByteExpr,
        else_value: ByteExpr,
    },
    ArrayConstant {
        default_value: u8,
    },
    ArrayStore {
        array: ArrayExpr,
        address: ByteExpr,
        value: ByteExpr,
    },
    ArraySelect {
        array: ArrayExpr,
        address: ByteExpr,
    },
}

#[derive(Debug)]
pub(crate) struct ExpressionArena {
    nodes: Vec<ExpressionNode>,
    maximum_nodes: Option<usize>,
    byte_constants: [Option<ByteExpr>; 256],
    bool_constants: [Option<BoolExpr>; 2],
    array_constants: BTreeMap<u8, ArrayExpr>,
    inputs: BTreeMap<u32, ByteExpr>,
}

impl ExpressionArena {
    pub(crate) fn new(maximum_nodes: Option<usize>) -> Self {
        Self {
            nodes: Vec::new(),
            maximum_nodes,
            byte_constants: [None; 256],
            bool_constants: [None; 2],
            array_constants: BTreeMap::new(),
            inputs: BTreeMap::new(),
        }
    }

    pub(crate) fn nodes(&self) -> &[ExpressionNode] {
        &self.nodes
    }

    pub(crate) fn constant_byte(&self, expression: ByteExpr) -> Option<u8> {
        match self.nodes.get(expression.0 as usize) {
            Some(ExpressionNode::ByteConstant { value }) => Some(*value),
            _ => None,
        }
    }

    fn push(&mut self, node: ExpressionNode) -> Result<u32, SymbolicError> {
        if self
            .maximum_nodes
            .is_some_and(|maximum| self.nodes.len() >= maximum)
        {
            return Err(SymbolicError::ResourceLimit(
                crate::SymbolicResourceLimit::ExpressionNodes,
            ));
        }
        let index =
            u32::try_from(self.nodes.len()).map_err(|_| SymbolicError::ExpressionIndexOverflow)?;
        self.nodes.push(node);
        Ok(index)
    }

    pub(crate) fn byte_constant(&mut self, value: u8) -> Result<ByteExpr, SymbolicError> {
        if let Some(expression) = self.byte_constants[usize::from(value)] {
            return Ok(expression);
        }
        let expression = ByteExpr(self.push(ExpressionNode::ByteConstant { value })?);
        self.byte_constants[usize::from(value)] = Some(expression);
        Ok(expression)
    }

    pub(crate) fn bool_constant(&mut self, value: bool) -> Result<BoolExpr, SymbolicError> {
        let index = usize::from(value);
        if let Some(expression) = self.bool_constants[index] {
            return Ok(expression);
        }
        let expression = BoolExpr(self.push(ExpressionNode::BoolConstant { value })?);
        self.bool_constants[index] = Some(expression);
        Ok(expression)
    }

    pub(crate) fn input(&mut self, index: u32) -> Result<ByteExpr, SymbolicError> {
        if let Some(expression) = self.inputs.get(&index) {
            return Ok(*expression);
        }
        let expression = ByteExpr(self.push(ExpressionNode::Input { index })?);
        self.inputs.insert(index, expression);
        Ok(expression)
    }

    pub(crate) fn add(
        &mut self,
        left: ByteExpr,
        right: ByteExpr,
    ) -> Result<ByteExpr, SymbolicError> {
        Ok(ByteExpr(self.push(ExpressionNode::Add { left, right })?))
    }

    pub(crate) fn subtract(
        &mut self,
        left: ByteExpr,
        right: ByteExpr,
    ) -> Result<ByteExpr, SymbolicError> {
        Ok(ByteExpr(
            self.push(ExpressionNode::Subtract { left, right })?,
        ))
    }

    pub(crate) fn nand(
        &mut self,
        left: ByteExpr,
        right: ByteExpr,
    ) -> Result<ByteExpr, SymbolicError> {
        Ok(ByteExpr(self.push(ExpressionNode::Nand { left, right })?))
    }

    pub(crate) fn shift_left(
        &mut self,
        value: ByteExpr,
        amount: ByteExpr,
    ) -> Result<ByteExpr, SymbolicError> {
        Ok(ByteExpr(
            self.push(ExpressionNode::ShiftLeft { value, amount })?,
        ))
    }

    pub(crate) fn logical_shift_right(
        &mut self,
        value: ByteExpr,
        amount: ByteExpr,
    ) -> Result<ByteExpr, SymbolicError> {
        Ok(ByteExpr(self.push(ExpressionNode::LogicalShiftRight {
            value,
            amount,
        })?))
    }

    pub(crate) fn equal(
        &mut self,
        left: ByteExpr,
        right: ByteExpr,
    ) -> Result<BoolExpr, SymbolicError> {
        Ok(BoolExpr(self.push(ExpressionNode::Equal { left, right })?))
    }

    pub(crate) fn unsigned_less_than(
        &mut self,
        left: ByteExpr,
        right: ByteExpr,
    ) -> Result<BoolExpr, SymbolicError> {
        Ok(BoolExpr(
            self.push(ExpressionNode::UnsignedLessThan { left, right })?,
        ))
    }

    pub(crate) fn unsigned_greater_than(
        &mut self,
        left: ByteExpr,
        right: ByteExpr,
    ) -> Result<BoolExpr, SymbolicError> {
        Ok(BoolExpr(self.push(
            ExpressionNode::UnsignedGreaterThan { left, right },
        )?))
    }

    pub(crate) fn bit_set(&mut self, value: ByteExpr, bit: u8) -> Result<BoolExpr, SymbolicError> {
        Ok(BoolExpr(self.push(ExpressionNode::BitSet { value, bit })?))
    }

    pub(crate) fn not(&mut self, value: BoolExpr) -> Result<BoolExpr, SymbolicError> {
        Ok(BoolExpr(self.push(ExpressionNode::Not { value })?))
    }

    pub(crate) fn or(&mut self, values: Vec<BoolExpr>) -> Result<BoolExpr, SymbolicError> {
        match values.as_slice() {
            [] => self.bool_constant(false),
            [value] => Ok(*value),
            _ => Ok(BoolExpr(self.push(ExpressionNode::Or { values })?)),
        }
    }

    pub(crate) fn if_then_else(
        &mut self,
        condition: BoolExpr,
        then_value: ByteExpr,
        else_value: ByteExpr,
    ) -> Result<ByteExpr, SymbolicError> {
        Ok(ByteExpr(self.push(ExpressionNode::IfThenElse {
            condition,
            then_value,
            else_value,
        })?))
    }

    pub(crate) fn array_constant(&mut self, default_value: u8) -> Result<ArrayExpr, SymbolicError> {
        if let Some(expression) = self.array_constants.get(&default_value) {
            return Ok(*expression);
        }
        let expression = ArrayExpr(self.push(ExpressionNode::ArrayConstant { default_value })?);
        self.array_constants.insert(default_value, expression);
        Ok(expression)
    }

    pub(crate) fn array_store(
        &mut self,
        array: ArrayExpr,
        address: ByteExpr,
        value: ByteExpr,
    ) -> Result<ArrayExpr, SymbolicError> {
        Ok(ArrayExpr(self.push(ExpressionNode::ArrayStore {
            array,
            address,
            value,
        })?))
    }

    pub(crate) fn array_select(
        &mut self,
        array: ArrayExpr,
        address: ByteExpr,
    ) -> Result<ByteExpr, SymbolicError> {
        Ok(ByteExpr(
            self.push(ExpressionNode::ArraySelect { array, address })?,
        ))
    }
}
