//! Trace-owner history binding types and Variant column resolution.
//!
//! A [`HistoryBinding`] decouples history storage and occurrence extraction from
//! hardcoded OTel attribute key spellings. The trace owner constructs a binding
//! identifying the containing Variant column (by optional stable Iceberg/Parquet
//! field ID and column name) and the explicit source paths for each bound
//! [`LogicalField`]; storage and extraction operate strictly on those bound
//! paths without inspecting unselected attributes.

use arrow::array::{Array, AsArray, BinaryArray, RecordBatch, StructArray};
use arrow::datatypes::{DataType, Schema};

use super::HistoryError;
use crate::tables::fields::PARQUET_FIELD_ID;

/// Logical history field identity preserved across bindings and occurrences.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LogicalField {
    /// Captured input conversation messages (`gen_ai.input.messages`).
    Input,
    /// Captured output conversation messages (`gen_ai.output.messages`).
    Output,
}

impl LogicalField {
    /// Canonical logical attribute name emitted by occurrences and search.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Input => "gen_ai.input.messages",
            Self::Output => "gen_ai.output.messages",
        }
    }

    /// Fixed array/wire index for this logical field (`0` for input, `1` for output).
    #[must_use]
    pub(super) const fn tag(self) -> u8 {
        match self {
            Self::Input => 0,
            Self::Output => 1,
        }
    }

    /// Decode a logical field from its wire tag.
    #[must_use]
    pub(super) const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Input),
            1 => Some(Self::Output),
            _ => None,
        }
    }
}

/// Supported physical/logical history shape within a bound Variant path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HistoryShape {
    /// Array of OTel `GenAI` message objects (native Variant list or JSON string).
    GenAiMessages,
}

impl HistoryShape {
    /// Stable wire tag for this shape.
    #[must_use]
    pub(super) const fn tag(self) -> u8 {
        match self {
            Self::GenAiMessages => 0,
        }
    }

    /// Decode a shape from its wire tag.
    #[must_use]
    pub(super) const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::GenAiMessages),
            _ => None,
        }
    }
}

/// Binding of one [`LogicalField`] to an explicit nested path inside the containing Variant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldBinding {
    /// Canonical logical field this path populates.
    logical_field: LogicalField,
    /// Non-empty explicit key path segments within the containing Variant object.
    path: Vec<String>,
    /// Supported message shape at the resolved path.
    shape: HistoryShape,
}

impl FieldBinding {
    /// Construct and validate a binding for `logical_field` at explicit `path` segments.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when `path` is empty or contains an empty segment.
    pub fn new(
        logical_field: LogicalField,
        path: Vec<String>,
        shape: HistoryShape,
    ) -> Result<Self, HistoryError> {
        if path.is_empty() {
            return Err(HistoryError::Input {
                detail: "field binding path is empty",
            });
        }
        if path.iter().any(String::is_empty) {
            return Err(HistoryError::Input {
                detail: "field binding path contains empty segment",
            });
        }
        Ok(Self {
            logical_field,
            path,
            shape,
        })
    }

    /// Logical field populated by this binding.
    #[must_use]
    pub const fn logical_field(&self) -> LogicalField {
        self.logical_field
    }

    /// Explicit source path segments within the containing Variant object.
    #[must_use]
    pub fn path(&self) -> &[String] {
        &self.path
    }

    /// Supported history shape at the target path.
    #[must_use]
    pub const fn shape(&self) -> HistoryShape {
        self.shape
    }
}

/// Opt-in trace-owner sensitive attribute fields extracted outside prefix-shared histories.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SensitiveField {
    /// Opt-in system instructions (`gen_ai.system_instructions`).
    SystemInstructions,
    /// Opt-in tool call arguments (`gen_ai.tool.call.arguments`).
    ToolCallArguments,
    /// Opt-in standalone tool call result (`gen_ai.tool.call.result`).
    ToolCallResult,
    /// Opt-in retrieval documents (`gen_ai.retrieval.documents`).
    RetrievalDocuments,
}

impl SensitiveField {
    /// Canonical logical attribute name emitted by occurrences and search.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SystemInstructions => "gen_ai.system_instructions",
            Self::ToolCallArguments => "gen_ai.tool.call.arguments",
            Self::ToolCallResult => "gen_ai.tool.call.result",
            Self::RetrievalDocuments => "gen_ai.retrieval.documents",
        }
    }

    /// Stable binary tag (`2..=5`, following `LogicalField::{Input = 0, Output = 1}`).
    #[must_use]
    pub(super) const fn tag(self) -> u8 {
        match self {
            Self::SystemInstructions => 2,
            Self::ToolCallArguments => 3,
            Self::ToolCallResult => 4,
            Self::RetrievalDocuments => 5,
        }
    }
}

/// Binding of one [`SensitiveField`] to an explicit nested path inside the containing Variant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SensitiveFieldBinding {
    /// Sensitive field this path populates.
    sensitive_field: SensitiveField,
    /// Non-empty explicit key path segments within the containing Variant object.
    path: Vec<String>,
}

impl SensitiveFieldBinding {
    /// Construct and validate a binding for `sensitive_field` at explicit `path` segments.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when `path` is empty or contains an empty segment.
    pub fn new(sensitive_field: SensitiveField, path: Vec<String>) -> Result<Self, HistoryError> {
        if path.is_empty() {
            return Err(HistoryError::Input {
                detail: "sensitive field binding path is empty",
            });
        }
        if path.iter().any(String::is_empty) {
            return Err(HistoryError::Input {
                detail: "sensitive field binding path contains empty segment",
            });
        }
        Ok(Self {
            sensitive_field,
            path,
        })
    }

    /// Sensitive field populated by this binding.
    #[must_use]
    pub const fn sensitive_field(&self) -> SensitiveField {
        self.sensitive_field
    }

    /// Explicit source path segments within the containing Variant object.
    #[must_use]
    pub fn path(&self) -> &[String] {
        &self.path
    }
}

/// Validated binding from a Variant column in a batch to logical history fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryBinding {
    /// Optional positive Parquet/Iceberg field ID of the containing Variant column.
    containing_field_id: Option<i32>,
    /// Non-empty name of the containing Variant column.
    containing_column: String,
    /// Non-empty, non-overlapping field bindings.
    fields: Vec<FieldBinding>,
    /// Optional trace-owner sensitive field bindings.
    sensitive_fields: Vec<SensitiveFieldBinding>,
}

impl HistoryBinding {
    /// Construct and validate a complete [`HistoryBinding`].
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when `containing_column` is empty,
    /// `containing_field_id` is non-positive, `fields` is empty, any logical field is
    /// duplicated, or any two source paths are equal or prefix-overlapping.
    pub fn new(
        containing_field_id: Option<i32>,
        containing_column: impl Into<String>,
        fields: Vec<FieldBinding>,
    ) -> Result<Self, HistoryError> {
        let containing_column = containing_column.into();
        if containing_column.is_empty() {
            return Err(HistoryError::Input {
                detail: "containing column name is empty",
            });
        }
        if matches!(containing_field_id, Some(id) if id <= 0) {
            return Err(HistoryError::Input {
                detail: "containing field id must be positive",
            });
        }
        if fields.is_empty() {
            return Err(HistoryError::Input {
                detail: "history binding has no fields",
            });
        }
        for (i, first) in fields.iter().enumerate() {
            for second in &fields[i + 1..] {
                if first.logical_field == second.logical_field {
                    return Err(HistoryError::Input {
                        detail: "duplicate logical field in history binding",
                    });
                }
                if first.path.starts_with(&second.path) || second.path.starts_with(&first.path) {
                    return Err(HistoryError::Input {
                        detail: "duplicate or prefix-overlapping source path in history binding",
                    });
                }
            }
        }
        Ok(Self {
            containing_field_id,
            containing_column,
            fields,
            sensitive_fields: Vec::new(),
        })
    }

    /// Attach validated trace-owner [`SensitiveFieldBinding`] mappings to this [`HistoryBinding`].
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] if any sensitive field is duplicated or if any path
    /// overlaps another sensitive path or any prefix-shared [`Self::fields`] path.
    pub fn with_sensitive_fields(
        mut self,
        sensitive_fields: Vec<SensitiveFieldBinding>,
    ) -> Result<Self, HistoryError> {
        for (i, first) in sensitive_fields.iter().enumerate() {
            for history in &self.fields {
                if first.path.starts_with(&history.path) || history.path.starts_with(&first.path) {
                    return Err(HistoryError::Input {
                        detail: "sensitive path overlaps bound history field path",
                    });
                }
            }
            for second in &sensitive_fields[i + 1..] {
                if first.sensitive_field == second.sensitive_field {
                    return Err(HistoryError::Input {
                        detail: "duplicate sensitive field in history binding",
                    });
                }
                if first.path.starts_with(&second.path) || second.path.starts_with(&first.path) {
                    return Err(HistoryError::Input {
                        detail: "duplicate or prefix-overlapping sensitive field path",
                    });
                }
            }
        }
        self.sensitive_fields = sensitive_fields;
        Ok(self)
    }

    /// Optional positive Parquet/Iceberg field ID of the containing column.
    #[must_use]
    pub const fn containing_field_id(&self) -> Option<i32> {
        self.containing_field_id
    }

    /// Name of the containing Variant column.
    #[must_use]
    pub fn containing_column(&self) -> &str {
        &self.containing_column
    }

    /// Bound logical fields and their explicit source paths.
    #[must_use]
    pub fn fields(&self) -> &[FieldBinding] {
        &self.fields
    }

    /// Bound sensitive fields and their explicit source paths.
    #[must_use]
    pub fn sensitive_fields(&self) -> &[SensitiveFieldBinding] {
        &self.sensitive_fields
    }

    /// Returns the explicit Variant source path for `sensitive_field`, if bound.
    #[must_use]
    pub(super) fn sensitive_path(&self, sensitive_field: SensitiveField) -> Option<&[String]> {
        self.sensitive_fields
            .iter()
            .find(|binding| binding.sensitive_field == sensitive_field)
            .map(SensitiveFieldBinding::path)
    }

    /// Whether `logical_field` is present in this binding.
    #[must_use]
    pub(super) fn contains_logical_field(&self, logical_field: LogicalField) -> bool {
        self.fields
            .iter()
            .any(|binding| binding.logical_field == logical_field)
    }

    /// Resolve the containing Variant column index in `schema` and validate its storage shape.
    ///
    /// Uses `PARQUET:field_id` when field IDs are stamped on `schema` and
    /// `containing_field_id` is present; otherwise resolves by `containing_column` name.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when the column is missing, duplicated, has a
    /// mismatched or invalid `PARQUET:field_id`, or lacks Variant `metadata` and `value`
    /// Binary storage children.
    pub(super) fn resolve_schema_index(&self, schema: &Schema) -> Result<usize, HistoryError> {
        self.resolve_schema_index_with_id(schema, self.containing_field_id)
    }

    /// Resolve the containing Variant column index in `schema` using `effective_field_id` when
    /// `schema` carries `PARQUET:field_id` metadata.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when the column is missing, duplicated, has a
    /// mismatched or invalid `PARQUET:field_id`, or lacks Variant `metadata` and `value`
    /// Binary storage children.
    pub(super) fn resolve_schema_index_with_id(
        &self,
        schema: &Schema,
        effective_field_id: Option<i32>,
    ) -> Result<usize, HistoryError> {
        let any_stamped = schema
            .fields()
            .iter()
            .any(|field| field.metadata().contains_key(PARQUET_FIELD_ID));
        let target_id = self.containing_field_id.or(effective_field_id);
        let index = if let (true, Some(expected_id)) = (any_stamped, target_id) {
            let mut matched = None;
            for (idx, field) in schema.fields().iter().enumerate() {
                let Some(raw) = field.metadata().get(PARQUET_FIELD_ID) else {
                    continue;
                };
                let parsed = raw.parse::<i32>().map_err(|_| HistoryError::Input {
                    detail: "invalid PARQUET:field_id metadata",
                })?;
                if parsed <= 0 {
                    return Err(HistoryError::Input {
                        detail: "containing PARQUET:field_id must be positive",
                    });
                }
                if parsed == expected_id {
                    if matched.is_some() {
                        return Err(HistoryError::Input {
                            detail: "duplicate PARQUET:field_id in batch schema",
                        });
                    }
                    matched = Some(idx);
                }
            }
            matched.ok_or(HistoryError::Input {
                detail: "containing PARQUET:field_id not found in batch schema",
            })?
        } else {
            let mut matched = None;
            for (idx, field) in schema.fields().iter().enumerate() {
                if field.name() == &self.containing_column {
                    if matched.is_some() {
                        return Err(HistoryError::Input {
                            detail: "duplicate containing column in batch schema",
                        });
                    }
                    matched = Some(idx);
                }
            }
            matched.ok_or(HistoryError::Input {
                detail: "containing column missing from batch schema",
            })?
        };

        let field = schema.field(index);
        let DataType::Struct(children) = field.data_type() else {
            return Err(HistoryError::Input {
                detail: "containing column is not Variant storage",
            });
        };
        let valid_children = children.len() == 2
            && children[0].name() == "metadata"
            && children[1].name() == "value"
            && children[0].data_type() == &DataType::Binary
            && children[1].data_type() == &DataType::Binary;
        if !valid_children {
            return Err(HistoryError::Input {
                detail: "containing column is not Variant storage",
            });
        }
        Ok(index)
    }

    /// Resolve the containing Variant column in `batch` and capture any stamped `PARQUET:field_id`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when the column cannot be resolved, has invalid/duplicate
    /// or mismatched `PARQUET:field_id` metadata, or lacks non-null Binary children.
    pub(super) fn resolve_column_effective<'b>(
        &self,
        batch: &'b RecordBatch,
    ) -> Result<(BoundColumn<'b>, Option<i32>), HistoryError> {
        let bound = self.resolve_column(batch)?;
        let schema = batch.schema();
        let effective_id =
            if let Some(raw) = schema.field(bound.index).metadata().get(PARQUET_FIELD_ID) {
                let parsed = raw.parse::<i32>().map_err(|_| HistoryError::Input {
                    detail: "invalid PARQUET:field_id metadata",
                })?;
                if parsed <= 0 {
                    return Err(HistoryError::Input {
                        detail: "containing PARQUET:field_id must be positive",
                    });
                }
                if self
                    .containing_field_id
                    .is_some_and(|expected| expected != parsed)
                {
                    return Err(HistoryError::Input {
                        detail: "containing PARQUET:field_id mismatch",
                    });
                }
                let duplicate = schema
                    .fields()
                    .iter()
                    .enumerate()
                    .filter(|&(idx, _)| idx != bound.index)
                    .any(|(_, field)| {
                        field
                            .metadata()
                            .get(PARQUET_FIELD_ID)
                            .and_then(|val| val.parse::<i32>().ok())
                            == Some(parsed)
                    });
                if duplicate {
                    return Err(HistoryError::Input {
                        detail: "duplicate PARQUET:field_id in batch schema",
                    });
                }
                Some(parsed)
            } else {
                self.containing_field_id
            };
        Ok((bound, effective_id))
    }

    /// Resolve and validate the containing Variant column arrays in `batch`.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Input`] when the column cannot be resolved or its `metadata`
    /// and `value` children are not non-null Binary arrays.
    pub(super) fn resolve_column<'b>(
        &self,
        batch: &'b RecordBatch,
    ) -> Result<BoundColumn<'b>, HistoryError> {
        let index = self.resolve_schema_index(batch.schema().as_ref())?;
        let column = batch
            .column(index)
            .as_struct_opt()
            .ok_or(HistoryError::Input {
                detail: "containing column is not Variant storage",
            })?;
        let valid_names = column
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .eq(["metadata", "value"]);
        if !valid_names {
            return Err(HistoryError::Input {
                detail: "containing column is not Variant storage",
            });
        }
        let child = |at: usize| {
            column
                .column(at)
                .as_binary_opt::<i32>()
                .filter(|child| child.null_count() == 0)
                .ok_or(HistoryError::Input {
                    detail: "containing column children are not non-null Binary",
                })
        };
        Ok(BoundColumn {
            index,
            column,
            metadata: child(0)?,
            value: child(1)?,
        })
    }
}

/// Borrowed handles to the resolved Variant column in a [`RecordBatch`].
pub(super) struct BoundColumn<'b> {
    /// Column index in the batch.
    pub(super) index: usize,
    /// The Variant storage struct array.
    pub(super) column: &'b StructArray,
    /// Non-null per-row Variant metadata bytes.
    pub(super) metadata: &'b BinaryArray,
    /// Non-null per-row Variant value bytes.
    pub(super) value: &'b BinaryArray,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow::array::{ArrayRef, BinaryArray, Int32Array, StructArray};
    use arrow::datatypes::{DataType, Field, Fields, Schema};
    use arrow::record_batch::RecordBatch;

    use super::{FieldBinding, HistoryBinding, HistoryShape, LogicalField};
    use crate::tables::fields::PARQUET_FIELD_ID;
    use crate::vortex::variant::history::HistoryError;

    /// Build a one-row Variant column with optional `PARQUET:field_id` metadata.
    ///
    /// # Panics
    ///
    /// Panics if constructing the Variant `StructArray` fails.
    fn variant_field_and_col(
        name: &str,
        field_id: Option<&str>,
        with_null_child: bool,
    ) -> (Field, ArrayRef) {
        let mut field = Field::new(
            name,
            DataType::Struct(Fields::from(vec![
                Field::new("metadata", DataType::Binary, false),
                Field::new("value", DataType::Binary, with_null_child),
            ])),
            false,
        );
        if let Some(id) = field_id {
            field = field.with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_owned(),
            )]));
        }
        let metadata: ArrayRef = Arc::new(BinaryArray::from_vec(vec![b"\x01\x00"]));
        let value: ArrayRef = if with_null_child {
            Arc::new(BinaryArray::from(vec![None::<&[u8]>]))
        } else {
            Arc::new(BinaryArray::from_vec(vec![b"\x00"]))
        };
        let struct_arr = StructArray::try_new(
            Fields::from(vec![
                Field::new("metadata", DataType::Binary, false),
                Field::new("value", DataType::Binary, with_null_child),
            ]),
            vec![metadata, value],
            None,
        )
        .expect("variant struct");
        (field, Arc::new(struct_arr))
    }

    /// Construct a valid `FieldBinding` with `HistoryShape::GenAiMessages`.
    ///
    /// # Panics
    ///
    /// Panics if `path` is empty or contains an empty segment.
    fn simple_field(logical: LogicalField, path: &[&str]) -> FieldBinding {
        FieldBinding::new(
            logical,
            path.iter().map(|s| (*s).to_owned()).collect(),
            HistoryShape::GenAiMessages,
        )
        .expect("valid field binding")
    }

    /// Invalid and ambiguous bindings are rejected at construction with `HistoryError::Input`.
    ///
    /// # Panics
    ///
    /// Panics if fixture validation or assertion checks fail.
    #[test]
    fn rejects_invalid_and_ambiguous_bindings() {
        assert!(matches!(
            FieldBinding::new(LogicalField::Input, vec![], HistoryShape::GenAiMessages),
            Err(HistoryError::Input { .. })
        ));
        assert!(matches!(
            FieldBinding::new(
                LogicalField::Input,
                vec!["a".into(), String::new()],
                HistoryShape::GenAiMessages
            ),
            Err(HistoryError::Input { .. })
        ));
        assert!(matches!(
            HistoryBinding::new(None, "", vec![simple_field(LogicalField::Input, &["a"])]),
            Err(HistoryError::Input { .. })
        ));
        assert!(matches!(
            HistoryBinding::new(
                Some(0),
                "attributes",
                vec![simple_field(LogicalField::Input, &["a"])]
            ),
            Err(HistoryError::Input { .. })
        ));
        assert!(matches!(
            HistoryBinding::new(
                Some(-5),
                "attributes",
                vec![simple_field(LogicalField::Input, &["a"])]
            ),
            Err(HistoryError::Input { .. })
        ));
        assert!(matches!(
            HistoryBinding::new(None, "attributes", vec![]),
            Err(HistoryError::Input { .. })
        ));
        assert!(matches!(
            HistoryBinding::new(
                None,
                "attributes",
                vec![
                    simple_field(LogicalField::Input, &["a"]),
                    simple_field(LogicalField::Input, &["b"]),
                ]
            ),
            Err(HistoryError::Input { .. })
        ));
        assert!(matches!(
            HistoryBinding::new(
                None,
                "attributes",
                vec![
                    simple_field(LogicalField::Input, &["a"]),
                    simple_field(LogicalField::Output, &["a"]),
                ]
            ),
            Err(HistoryError::Input { .. })
        ));
        assert!(matches!(
            HistoryBinding::new(
                None,
                "attributes",
                vec![
                    simple_field(LogicalField::Input, &["nested"]),
                    simple_field(LogicalField::Output, &["nested", "out"]),
                ]
            ),
            Err(HistoryError::Input { .. })
        ));
        assert!(matches!(
            HistoryBinding::new(
                None,
                "attributes",
                vec![
                    simple_field(LogicalField::Input, &["nested", "in"]),
                    simple_field(LogicalField::Output, &["nested"]),
                ]
            ),
            Err(HistoryError::Input { .. })
        ));

        let valid = HistoryBinding::new(
            Some(14),
            "attributes",
            vec![
                simple_field(LogicalField::Input, &["nested", "in"]),
                simple_field(LogicalField::Output, &["nested", "out"]),
            ],
        )
        .expect("disjoint sibling nested paths are valid");
        assert_eq!(valid.containing_field_id(), Some(14));
        assert_eq!(valid.containing_column(), "attributes");
        assert_eq!(LogicalField::Input.name(), "gen_ai.input.messages");
        assert_eq!(LogicalField::Output.name(), "gen_ai.output.messages");
    }

    /// Column resolution uses `PARQUET:field_id` when stamped and falls back to name when not.
    ///
    /// # Panics
    ///
    /// Panics if fixture batch construction or resolution assertions fail.
    #[test]
    fn resolves_by_field_id_when_stamped_and_by_name_when_unstamped() {
        let binding = HistoryBinding::new(
            Some(14),
            "attributes",
            vec![simple_field(LogicalField::Input, &["in"])],
        )
        .expect("binding");

        // Unstamped batch resolves by column name.
        let (f_attr, c_attr) = variant_field_and_col("attributes", None, false);
        let unstamped = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int32, false),
                f_attr,
            ])),
            vec![Arc::new(Int32Array::from(vec![1])), c_attr],
        )
        .expect("batch");
        assert_eq!(
            binding.resolve_column(&unstamped).expect("unstamped").index,
            1
        );

        // Stamped batch resolves by PARQUET:field_id even across column rename.
        let (f_renamed, c_renamed) = variant_field_and_col("renamed_attributes", Some("14"), false);
        let stamped = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int32, false).with_metadata(HashMap::from([(
                    PARQUET_FIELD_ID.to_owned(),
                    "1".to_owned(),
                )])),
                f_renamed,
            ])),
            vec![Arc::new(Int32Array::from(vec![1])), c_renamed],
        )
        .expect("batch");
        assert_eq!(binding.resolve_column(&stamped).expect("stamped").index, 1);

        // Mismatched field ID rejects.
        let (f_wrong, c_wrong) = variant_field_and_col("attributes", Some("99"), false);
        let mismatched = RecordBatch::try_new(Arc::new(Schema::new(vec![f_wrong])), vec![c_wrong])
            .expect("batch");
        assert!(matches!(
            binding.resolve_column(&mismatched),
            Err(HistoryError::Input { .. })
        ));

        // Duplicate field ID rejects.
        let (f_dup1, c_dup1) = variant_field_and_col("a", Some("14"), false);
        let (f_dup2, c_dup2) = variant_field_and_col("b", Some("14"), false);
        let duplicated = RecordBatch::try_new(
            Arc::new(Schema::new(vec![f_dup1, f_dup2])),
            vec![c_dup1, c_dup2],
        )
        .expect("batch");
        assert!(matches!(
            binding.resolve_column(&duplicated),
            Err(HistoryError::Input { .. })
        ));

        // Non-null Binary child requirement rejects nullable-populated children.
        let (f_null, c_null) = variant_field_and_col("attributes", None, true);
        let bad_child =
            RecordBatch::try_new(Arc::new(Schema::new(vec![f_null])), vec![c_null]).expect("batch");
        assert!(matches!(
            binding.resolve_column(&bad_child),
            Err(HistoryError::Input { .. })
        ));
    }
}
