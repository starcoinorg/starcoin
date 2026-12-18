// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

// Copyright (c) The Diem Core Contributors
// SPDX-License-Identifier: Apache-2.0

//! Loaded representation for runtime types.

use move_binary_format::file_format::AbilitySet;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use starcoin_vm_types::{
    account_address::AccountAddress,
    errors::{PartialVMError, PartialVMResult},
    identifier::Identifier,
    language_storage::{StructTag, TypeTag},
    value::{MoveStructLayout, MoveTypeLayout},
    vm_status::StatusCode,
};
use std::convert::TryInto;

#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq)]
pub struct WrappedAbilitySet(pub AbilitySet);

impl Serialize for WrappedAbilitySet {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.0.into_u8().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for WrappedAbilitySet {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let byte = u8::deserialize(deserializer)?;
        Ok(WrappedAbilitySet(AbilitySet::from_u8(byte).ok_or_else(
            || serde::de::Error::custom(format!("Invalid ability set: {:X}", byte)),
        )?))
    }
}

/// VM representation of a struct type in Move.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct FatStructType {
    pub address: AccountAddress,
    pub module: Identifier,
    pub name: Identifier,
    pub abilities: WrappedAbilitySet,
    pub ty_args: Vec<FatType>,
    pub layout: Vec<FatType>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum FatType {
    Bool,
    U8,
    U64,
    U128,
    Address,
    Signer,
    Vector(Box<FatType>),
    Struct(Box<FatStructType>),
    Reference(Box<FatType>),
    MutableReference(Box<FatType>),
    TyParam(usize),
    // NOTE: Added in bytecode version v6, do not reorder!
    U16,
    U32,
    U256,
}

const MAX_FAT_TYPE_SUBST_NODES: usize = 10_000;
const MAX_FAT_TYPE_SUBST_DEPTH: usize = 128;

impl FatStructType {
    pub fn subst(&self, ty_args: &[FatType]) -> PartialVMResult<FatStructType> {
        let mut budget = MAX_FAT_TYPE_SUBST_NODES;
        self.subst_with_budget(ty_args, &mut budget, 0)
    }

    fn subst_with_budget(
        &self,
        ty_args: &[FatType],
        budget: &mut usize,
        depth: usize,
    ) -> PartialVMResult<FatStructType> {
        if depth > MAX_FAT_TYPE_SUBST_DEPTH {
            return Err(PartialVMError::new(StatusCode::VM_MAX_VALUE_DEPTH_REACHED));
        }
        if *budget == 0 {
            return Err(PartialVMError::new(StatusCode::TOO_MANY_TYPE_NODES));
        }
        *budget -= 1;
        Ok(Self {
            address: self.address,
            module: self.module.clone(),
            name: self.name.clone(),
            abilities: self.abilities,
            ty_args: self
                .ty_args
                .iter()
                .map(|ty| ty.subst_with_budget(ty_args, budget, depth + 1))
                .collect::<PartialVMResult<_>>()?,
            layout: self
                .layout
                .iter()
                .map(|ty| ty.subst_with_budget(ty_args, budget, depth + 1))
                .collect::<PartialVMResult<_>>()?,
        })
    }

    pub fn struct_tag(&self) -> PartialVMResult<StructTag> {
        let ty_args = self
            .ty_args
            .iter()
            .map(|ty| ty.type_tag())
            .collect::<PartialVMResult<Vec<_>>>()?;
        Ok(StructTag {
            address: self.address,
            module: self.module.clone(),
            name: self.name.clone(),
            type_params: ty_args,
        })
    }
}

impl FatType {
    pub fn subst(&self, ty_args: &[FatType]) -> PartialVMResult<FatType> {
        let mut budget = MAX_FAT_TYPE_SUBST_NODES;
        self.subst_with_budget(ty_args, &mut budget, 0)
    }

    fn subst_with_budget(
        &self,
        ty_args: &[FatType],
        budget: &mut usize,
        depth: usize,
    ) -> PartialVMResult<FatType> {
        use FatType::*;

        if depth > MAX_FAT_TYPE_SUBST_DEPTH {
            return Err(PartialVMError::new(StatusCode::VM_MAX_VALUE_DEPTH_REACHED));
        }
        if *budget == 0 {
            return Err(PartialVMError::new(StatusCode::TOO_MANY_TYPE_NODES));
        }
        *budget -= 1;

        let res = match self {
            TyParam(idx) => match ty_args.get(*idx) {
                Some(ty) => ty.clone_with_budget(budget, depth)?,
                None => {
                    return Err(
                        PartialVMError::new(StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR)
                            .with_message(format!(
                            "fat type substitution failed: index out of bounds -- len {} got {}",
                            ty_args.len(),
                            idx
                        )),
                    );
                }
            },

            Bool => Bool,
            U8 => U8,
            U64 => U64,
            U128 => U128,
            Address => Address,
            Signer => Signer,
            Vector(ty) => Vector(Box::new(ty.subst_with_budget(ty_args, budget, depth + 1)?)),
            Reference(ty) => Reference(Box::new(ty.subst_with_budget(
                ty_args,
                budget,
                depth + 1,
            )?)),
            MutableReference(ty) => MutableReference(Box::new(ty.subst_with_budget(
                ty_args,
                budget,
                depth + 1,
            )?)),

            Struct(struct_ty) => Struct(Box::new(struct_ty.subst_with_budget(
                ty_args,
                budget,
                depth + 1,
            )?)),

            U16 => U16,
            U32 => U32,
            U256 => U256,
        };

        Ok(res)
    }

    fn clone_with_budget(&self, budget: &mut usize, depth: usize) -> PartialVMResult<FatType> {
        if depth > MAX_FAT_TYPE_SUBST_DEPTH {
            return Err(PartialVMError::new(StatusCode::VM_MAX_VALUE_DEPTH_REACHED));
        }
        if *budget == 0 {
            return Err(PartialVMError::new(StatusCode::TOO_MANY_TYPE_NODES));
        }
        *budget -= 1;
        Ok(match self {
            FatType::Vector(ty) => FatType::Vector(Box::new(ty.clone_with_budget(budget, depth + 1)?)),
            FatType::Reference(ty) => {
                FatType::Reference(Box::new(ty.clone_with_budget(budget, depth + 1)?))
            }
            FatType::MutableReference(ty) => {
                FatType::MutableReference(Box::new(ty.clone_with_budget(budget, depth + 1)?))
            }
            FatType::Struct(s) => FatType::Struct(Box::new(FatStructType {
                address: s.address,
                module: s.module.clone(),
                name: s.name.clone(),
                abilities: s.abilities,
                ty_args: s
                    .ty_args
                    .iter()
                    .map(|t| t.clone_with_budget(budget, depth + 1))
                    .collect::<PartialVMResult<_>>()?,
                layout: s
                    .layout
                    .iter()
                    .map(|t| t.clone_with_budget(budget, depth + 1))
                    .collect::<PartialVMResult<_>>()?,
            })),
            other => other.clone(),
        })
    }

    pub fn type_tag(&self) -> PartialVMResult<TypeTag> {
        use FatType::*;

        let res = match self {
            Bool => TypeTag::Bool,
            U8 => TypeTag::U8,
            U64 => TypeTag::U64,
            U128 => TypeTag::U128,
            Address => TypeTag::Address,
            Signer => TypeTag::Signer,
            Vector(ty) => TypeTag::Vector(Box::new(ty.type_tag()?)),
            Struct(struct_ty) => TypeTag::Struct(Box::new(struct_ty.struct_tag()?)),

            Reference(_) | MutableReference(_) | TyParam(_) => {
                return Err(
                    PartialVMError::new(StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR)
                        .with_message(format!("cannot derive type tag for {:?}", self)),
                )
            }

            U16 => TypeTag::U16,
            U32 => TypeTag::U32,
            U256 => TypeTag::U256,
        };

        Ok(res)
    }
}

impl TryInto<MoveStructLayout> for &FatStructType {
    type Error = PartialVMError;

    fn try_into(self) -> Result<MoveStructLayout, Self::Error> {
        Ok(MoveStructLayout::new(
            self.layout
                .iter()
                .map(|ty| ty.try_into())
                .collect::<PartialVMResult<Vec<_>>>()?,
        ))
    }
}

impl TryInto<MoveTypeLayout> for &FatType {
    type Error = PartialVMError;

    fn try_into(self) -> Result<MoveTypeLayout, Self::Error> {
        Ok(match self {
            FatType::Address => MoveTypeLayout::Address,
            FatType::U8 => MoveTypeLayout::U8,
            FatType::U64 => MoveTypeLayout::U64,
            FatType::U128 => MoveTypeLayout::U128,
            FatType::Bool => MoveTypeLayout::Bool,
            FatType::Vector(v) => MoveTypeLayout::Vector(Box::new(v.as_ref().try_into()?)),
            FatType::Struct(s) => MoveTypeLayout::Struct(MoveStructLayout::new(
                s.layout
                    .iter()
                    .map(|ty| ty.try_into())
                    .collect::<PartialVMResult<Vec<_>>>()?,
            )),
            FatType::Signer => MoveTypeLayout::Signer,
            FatType::U16 => MoveTypeLayout::U16,
            FatType::U32 => MoveTypeLayout::U32,
            FatType::U256 => MoveTypeLayout::U256,
            _ => return Err(PartialVMError::new(StatusCode::ABORT_TYPE_MISMATCH_ERROR)),
        })
    }
}
