// SPDX-License-Identifier: AGPL-3.0-only
//! Versioned, top-level collection schema definitions and document validation.

use std::collections::BTreeMap;

use crate::{Document, Error, Result, Value};

/// Maximum number of fields in one persisted collection schema.
pub const MAX_SCHEMA_FIELDS: usize = 128;
/// Maximum UTF-8 bytes in one top-level schema field name.
pub const MAX_SCHEMA_FIELD_NAME_BYTES: usize = 255;
/// Maximum encoded size of one schema definition.
pub const MAX_SCHEMA_BYTES: usize = 64 * 1024;

/// A JSON-like value kind accepted by a collection field rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FieldType {
    Null = 0,
    Bool = 1,
    Integer = 2,
    Float = 3,
    Number = 4,
    String = 5,
    Binary = 6,
    Array = 7,
    Object = 8,
}

/// Constraints applied to one top-level field.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldConstraint {
    value_type: FieldType,
    required: bool,
    nullable: bool,
    min_number: Option<f64>,
    max_number: Option<f64>,
    min_integer: Option<i64>,
    max_integer: Option<i64>,
    min_length: Option<u32>,
    max_length: Option<u32>,
}

impl FieldConstraint {
    /// Creates a type rule. Fields are optional and non-nullable by default.
    pub const fn new(value_type: FieldType) -> Self {
        Self {
            value_type,
            required: false,
            nullable: false,
            min_number: None,
            max_number: None,
            min_integer: None,
            max_integer: None,
            min_length: None,
            max_length: None,
        }
    }

    /// Makes the field required in every document.
    pub const fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Allows an explicit `Value::Null` in addition to the declared type.
    pub const fn nullable(mut self) -> Self {
        self.nullable = true;
        self
    }

    /// Adds inclusive numeric bounds. Bounds must be finite and ordered.
    pub fn numeric_range(mut self, min: Option<f64>, max: Option<f64>) -> Result<Self> {
        if min.is_some_and(|value| !value.is_finite())
            || max.is_some_and(|value| !value.is_finite())
            || matches!((min, max), (Some(min), Some(max)) if min > max)
            || !matches!(
                self.value_type,
                FieldType::Integer | FieldType::Float | FieldType::Number
            )
        {
            return Err(Error::InvalidInput("invalid numeric schema range".into()));
        }
        self.min_number = min;
        self.max_number = max;
        Ok(self)
    }

    /// Adds inclusive, exact integer bounds for integer fields.
    pub fn integer_range(mut self, min: Option<i64>, max: Option<i64>) -> Result<Self> {
        if matches!((min, max), (Some(min), Some(max)) if min > max)
            || self.value_type != FieldType::Integer
        {
            return Err(Error::InvalidInput("invalid integer schema range".into()));
        }
        self.min_integer = min;
        self.max_integer = max;
        Ok(self)
    }

    /// Adds inclusive length bounds for strings, binary values, arrays or objects.
    pub fn length_range(mut self, min: Option<u32>, max: Option<u32>) -> Result<Self> {
        if matches!((min, max), (Some(min), Some(max)) if min > max)
            || !matches!(
                self.value_type,
                FieldType::String | FieldType::Binary | FieldType::Array | FieldType::Object
            )
        {
            return Err(Error::InvalidInput("invalid schema length range".into()));
        }
        self.min_length = min;
        self.max_length = max;
        Ok(self)
    }

    fn validate(&self, value: &Value, field: &str) -> Result<()> {
        if matches!(value, Value::Null) {
            return if self.nullable || self.value_type == FieldType::Null {
                Ok(())
            } else {
                Err(schema_violation(field, "null is not allowed"))
            };
        }

        let matches_type = match (self.value_type, value) {
            (FieldType::Bool, Value::Bool(_))
            | (FieldType::Integer, Value::Integer(_))
            | (FieldType::Float, Value::Float(_))
            | (FieldType::String, Value::String(_))
            | (FieldType::Binary, Value::Binary(_))
            | (FieldType::Array, Value::Array(_))
            | (FieldType::Object, Value::Object(_)) => true,
            (FieldType::Number, Value::Integer(_) | Value::Float(_)) => true,
            _ => false,
        };
        if !matches_type {
            return Err(schema_violation(field, "value has the wrong type"));
        }

        if let Value::Float(number) = value {
            if !number.is_finite() {
                return Err(schema_violation(field, "number must be finite"));
            }
        }
        let outside_numeric_range = match value {
            Value::Integer(number) => {
                let number = i128::from(*number);
                self.min_integer.is_some_and(|min| number < i128::from(min))
                    || self.max_integer.is_some_and(|max| number > i128::from(max))
                    || self
                        .min_number
                        .is_some_and(|min| number < min.ceil() as i128)
                    || self
                        .max_number
                        .is_some_and(|max| number > max.floor() as i128)
            }
            Value::Float(number) => {
                self.min_number.is_some_and(|min| *number < min)
                    || self.max_number.is_some_and(|max| *number > max)
            }
            _ => false,
        };
        if outside_numeric_range {
            return Err(schema_violation(
                field,
                "number is outside its allowed range",
            ));
        }

        let length = match value {
            Value::String(value) => Some(value.len()),
            Value::Binary(value) => Some(value.len()),
            Value::Array(value) => Some(value.len()),
            Value::Object(value) => Some(value.len()),
            _ => None,
        };
        if let Some(length) = length {
            if self.min_length.is_some_and(|min| length < min as usize)
                || self.max_length.is_some_and(|max| length > max as usize)
            {
                return Err(schema_violation(
                    field,
                    "value length is outside its allowed range",
                ));
            }
        }
        Ok(())
    }
}

/// A monotone, explicitly versioned schema for a collection.
///
/// Rules are top-level only in this initial format. Unknown fields can be
/// allowed or rejected explicitly; missing and `Null` values are distinct.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectionSchema {
    version: u64,
    allow_unknown_fields: bool,
    fields: BTreeMap<String, FieldConstraint>,
}

impl CollectionSchema {
    /// Creates a schema definition. Version zero is reserved and rejected.
    pub fn new(version: u64, allow_unknown_fields: bool) -> Result<Self> {
        if version == 0 {
            return Err(Error::InvalidInput(
                "schema version must be positive".into(),
            ));
        }
        Ok(Self {
            version,
            allow_unknown_fields,
            fields: BTreeMap::new(),
        })
    }

    /// Adds a unique top-level field rule.
    pub fn with_field(
        mut self,
        name: impl Into<String>,
        constraint: FieldConstraint,
    ) -> Result<Self> {
        let name = name.into();
        if name.is_empty()
            || name.len() > MAX_SCHEMA_FIELD_NAME_BYTES
            || name.contains('\0')
            || self.fields.contains_key(&name)
            || self.fields.len() >= MAX_SCHEMA_FIELDS
        {
            return Err(Error::InvalidInput(
                "invalid or duplicate schema field".into(),
            ));
        }
        self.fields.insert(name, constraint);
        Ok(self)
    }

    /// Returns this schema's monotonically increasing version.
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Validates a complete document against this schema.
    pub fn validate(&self, document: &Document) -> Result<()> {
        for (name, constraint) in &self.fields {
            match document.get(name) {
                Some(value) => constraint.validate(value, name)?,
                None if constraint.required => {
                    return Err(schema_violation(name, "required field is missing"));
                }
                None => {}
            }
        }
        if !self.allow_unknown_fields {
            if let Some(name) = document
                .fields()
                .keys()
                .find(|name| !self.fields.contains_key(*name))
            {
                return Err(schema_violation(
                    name,
                    "field is not declared in the schema",
                ));
            }
        }
        Ok(())
    }

    /// Returns schema fields in deterministic lexical order.
    pub fn fields(&self) -> &BTreeMap<String, FieldConstraint> {
        &self.fields
    }

    /// Returns whether undeclared fields are allowed.
    pub const fn allows_unknown_fields(&self) -> bool {
        self.allow_unknown_fields
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = Vec::with_capacity(16 + self.fields.len() * 32);
        bytes.extend_from_slice(&self.version.to_be_bytes());
        bytes.push(u8::from(self.allow_unknown_fields));
        bytes.extend_from_slice(&(self.fields.len() as u16).to_be_bytes());
        for (name, rule) in &self.fields {
            let name_length = u16::try_from(name.len())
                .map_err(|_| Error::InvalidInput("schema field name is too long".into()))?;
            bytes.extend_from_slice(&name_length.to_be_bytes());
            bytes.extend_from_slice(name.as_bytes());
            bytes.push(rule.value_type as u8);
            let flags = u8::from(rule.required)
                | (u8::from(rule.nullable) << 1)
                | (u8::from(rule.min_number.is_some()) << 2)
                | (u8::from(rule.max_number.is_some()) << 3)
                | (u8::from(rule.min_length.is_some()) << 4)
                | (u8::from(rule.max_length.is_some()) << 5)
                | (u8::from(rule.min_integer.is_some()) << 6)
                | (u8::from(rule.max_integer.is_some()) << 7);
            bytes.push(flags);
            if let Some(value) = rule.min_number {
                bytes.extend_from_slice(&value.to_bits().to_be_bytes());
            }
            if let Some(value) = rule.max_number {
                bytes.extend_from_slice(&value.to_bits().to_be_bytes());
            }
            if let Some(value) = rule.min_length {
                bytes.extend_from_slice(&value.to_be_bytes());
            }
            if let Some(value) = rule.max_length {
                bytes.extend_from_slice(&value.to_be_bytes());
            }
            if let Some(value) = rule.min_integer {
                bytes.extend_from_slice(&value.to_be_bytes());
            }
            if let Some(value) = rule.max_integer {
                bytes.extend_from_slice(&value.to_be_bytes());
            }
            if bytes.len() > MAX_SCHEMA_BYTES {
                return Err(Error::Limit("encoded schema exceeds 64 KiB".into()));
            }
        }
        Ok(bytes)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_SCHEMA_BYTES {
            return Err(Error::Integrity("schema record exceeds 64 KiB".into()));
        }
        let mut input = SchemaCursor { bytes, offset: 0 };
        let version = input.u64()?;
        let allow_unknown_fields = match input.u8()? {
            0 => false,
            1 => true,
            _ => return Err(Error::Integrity("invalid schema flags".into())),
        };
        let field_count = usize::from(input.u16()?);
        if field_count > MAX_SCHEMA_FIELDS {
            return Err(Error::Integrity(
                "schema field count exceeds its limit".into(),
            ));
        }
        let mut schema = Self::new(version, allow_unknown_fields)
            .map_err(|_| Error::Integrity("schema version is invalid".into()))?;
        for _ in 0..field_count {
            let name_length = usize::from(input.u16()?);
            if name_length == 0 || name_length > MAX_SCHEMA_FIELD_NAME_BYTES {
                return Err(Error::Integrity(
                    "schema field name length is invalid".into(),
                ));
            }
            let name = std::str::from_utf8(input.bytes(name_length)?)
                .map_err(|_| Error::Integrity("schema field name is not UTF-8".into()))?
                .to_owned();
            let value_type = match input.u8()? {
                0 => FieldType::Null,
                1 => FieldType::Bool,
                2 => FieldType::Integer,
                3 => FieldType::Float,
                4 => FieldType::Number,
                5 => FieldType::String,
                6 => FieldType::Binary,
                7 => FieldType::Array,
                8 => FieldType::Object,
                _ => return Err(Error::Integrity("unknown schema field type".into())),
            };
            let flags = input.u8()?;
            let mut constraint = FieldConstraint::new(value_type);
            if flags & 1 != 0 {
                constraint = constraint.required();
            }
            if flags & 2 != 0 {
                constraint = constraint.nullable();
            }
            let min_number = if flags & (1 << 2) != 0 {
                Some(input.f64()?)
            } else {
                None
            };
            let max_number = if flags & (1 << 3) != 0 {
                Some(input.f64()?)
            } else {
                None
            };
            if min_number.is_some() || max_number.is_some() {
                constraint = constraint
                    .numeric_range(min_number, max_number)
                    .map_err(|_| Error::Integrity("schema numeric bounds are invalid".into()))?;
            }
            let min_length = if flags & (1 << 4) != 0 {
                Some(input.u32()?)
            } else {
                None
            };
            let max_length = if flags & (1 << 5) != 0 {
                Some(input.u32()?)
            } else {
                None
            };
            if min_length.is_some() || max_length.is_some() {
                constraint = constraint
                    .length_range(min_length, max_length)
                    .map_err(|_| Error::Integrity("schema length bounds are invalid".into()))?;
            }
            let min_integer = if flags & (1 << 6) != 0 {
                Some(input.i64()?)
            } else {
                None
            };
            let max_integer = if flags & (1 << 7) != 0 {
                Some(input.i64()?)
            } else {
                None
            };
            if min_integer.is_some() || max_integer.is_some() {
                constraint = constraint
                    .integer_range(min_integer, max_integer)
                    .map_err(|_| Error::Integrity("schema integer bounds are invalid".into()))?;
            }
            schema = schema
                .with_field(name, constraint)
                .map_err(|_| Error::Integrity("duplicate or invalid schema field".into()))?;
        }
        if input.offset != bytes.len() {
            return Err(Error::Integrity("trailing bytes in schema record".into()));
        }
        Ok(schema)
    }
}

struct SchemaCursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl SchemaCursor<'_> {
    fn bytes(&mut self, length: usize) -> Result<&[u8]> {
        let end = self
            .offset
            .checked_add(length)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| Error::Integrity("truncated schema record".into()))?;
        let value = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(value)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(
            self.bytes(2)?.try_into().expect("fixed length"),
        ))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(
            self.bytes(4)?.try_into().expect("fixed length"),
        ))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(
            self.bytes(8)?.try_into().expect("fixed length"),
        ))
    }

    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_be_bytes(
            self.bytes(8)?.try_into().expect("fixed length"),
        ))
    }

    fn f64(&mut self) -> Result<f64> {
        let value = f64::from_bits(self.u64()?);
        if !value.is_finite() {
            return Err(Error::Integrity("non-finite schema numeric bound".into()));
        }
        Ok(value)
    }
}

fn schema_violation(field: &str, reason: &str) -> Error {
    Error::ConstraintViolation(format!("schema field {field:?}: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> CollectionSchema {
        CollectionSchema::new(1, false)
            .unwrap()
            .with_field(
                "name",
                FieldConstraint::new(FieldType::String)
                    .required()
                    .length_range(Some(1), Some(40))
                    .unwrap(),
            )
            .unwrap()
            .with_field(
                "coins",
                FieldConstraint::new(FieldType::Integer)
                    .integer_range(Some(0), Some(1_000_000))
                    .unwrap(),
            )
            .unwrap()
    }

    #[test]
    fn validates_required_types_ranges_and_unknown_fields() {
        let valid = Document::empty()
            .with("name", Value::String("Neko".into()))
            .with("coins", Value::Integer(42));
        assert!(schema().validate(&valid).is_ok());

        assert!(schema().validate(&Document::empty()).is_err());
        assert!(
            schema()
                .validate(&Document::empty().with("name", Value::Integer(3)))
                .is_err()
        );
        assert!(
            schema()
                .validate(&Document::empty().with("name", Value::String(String::new())))
                .is_err()
        );
        assert!(
            schema()
                .validate(
                    &Document::empty()
                        .with("name", Value::String("Neko".into()))
                        .with("coins", Value::Integer(-1))
                )
                .is_err()
        );
        assert!(
            schema()
                .validate(
                    &Document::empty()
                        .with("name", Value::String("Neko".into()))
                        .with("admin", Value::Bool(true))
                )
                .is_err()
        );
    }

    #[test]
    fn distinguishes_missing_and_nullable_values_and_rejects_bad_bounds() {
        let nullable = CollectionSchema::new(2, true)
            .unwrap()
            .with_field(
                "nickname",
                FieldConstraint::new(FieldType::String).nullable(),
            )
            .unwrap();
        assert!(
            nullable
                .validate(&Document::empty().with("nickname", Value::Null))
                .is_ok()
        );
        assert!(
            FieldConstraint::new(FieldType::String)
                .length_range(Some(4), Some(3))
                .is_err()
        );
        assert!(
            FieldConstraint::new(FieldType::Integer)
                .numeric_range(Some(f64::NAN), None)
                .is_err()
        );
        assert!(CollectionSchema::new(0, true).is_err());
        let large_integer = CollectionSchema::new(3, false)
            .unwrap()
            .with_field(
                "id",
                FieldConstraint::new(FieldType::Integer)
                    .integer_range(Some(9_007_199_254_740_993), None)
                    .unwrap(),
            )
            .unwrap();
        assert!(
            large_integer
                .validate(&Document::empty().with("id", Value::Integer(9_007_199_254_740_993)))
                .is_ok()
        );
        assert!(
            large_integer
                .validate(&Document::empty().with("id", Value::Integer(9_007_199_254_740_992)))
                .is_err()
        );
    }

    #[test]
    fn schema_encoding_is_deterministic_bounded_and_rejects_malformed_records() {
        let definition = schema();
        let encoded = definition.encode().unwrap();
        assert_eq!(CollectionSchema::decode(&encoded).unwrap(), definition);
        assert_eq!(definition.encode().unwrap(), encoded);
        assert!(CollectionSchema::decode(&encoded[..encoded.len() - 1]).is_err());
        let mut invalid_field_length = encoded.clone();
        invalid_field_length[11] = u8::MAX;
        assert!(CollectionSchema::decode(&invalid_field_length).is_err());
        assert!(CollectionSchema::decode(&vec![0; MAX_SCHEMA_BYTES + 1]).is_err());
    }
}
