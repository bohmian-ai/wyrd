//! Trace-table owner for `GenAI` history bindings on `bifrost.traces.spans`.
//!
//! This module owns the OTel `GenAI` attribute key defaults (`gen_ai.input.messages`,
//! `gen_ai.output.messages`) and validates caller-supplied alternate attribute mappings
//! against [`SPAN_FIELDS`] so the underlying history codec stays independent of
//! trace-specific key spellings.

use std::sync::LazyLock;

use wyrd_spec::vala::trace::attributes::{
    GEN_AI_RETRIEVAL_DOCUMENTS, GEN_AI_SYSTEM_INSTRUCTIONS, GEN_AI_TOOL_CALL_ARGUMENTS,
    GEN_AI_TOOL_CALL_RESULT,
};

use super::spans::SPAN_FIELDS;
use crate::tables::fields::CanonicalType;
use crate::vortex::variant::history::{
    FieldBinding, HistoryBinding, HistoryError, HistoryShape, LogicalField, SensitiveField,
    SensitiveFieldBinding,
};

/// Default Variant column carrying OTel span attributes.
pub const DEFAULT_SPAN_HISTORY_COLUMN: &str = "attributes";

/// Default OTel attribute key for captured input messages.
pub const DEFAULT_INPUT_MESSAGES_KEY: &str = "gen_ai.input.messages";

/// Default OTel attribute key for captured output messages.
pub const DEFAULT_OUTPUT_MESSAGES_KEY: &str = "gen_ai.output.messages";

/// Default OTel `GenAI` sensitive field bindings attached to span history bindings.
///
/// # Panics
///
/// Never panics: the static OTel `GenAI` attribute keys satisfy [`SensitiveFieldBinding::new`].
fn default_sensitive_fields() -> Vec<SensitiveFieldBinding> {
    vec![
        SensitiveFieldBinding::new(
            SensitiveField::SystemInstructions,
            vec![GEN_AI_SYSTEM_INSTRUCTIONS.to_owned()],
        )
        .expect("default system_instructions binding is valid"),
        SensitiveFieldBinding::new(
            SensitiveField::ToolCallArguments,
            vec![GEN_AI_TOOL_CALL_ARGUMENTS.to_owned()],
        )
        .expect("default tool_call_arguments binding is valid"),
        SensitiveFieldBinding::new(
            SensitiveField::ToolCallResult,
            vec![GEN_AI_TOOL_CALL_RESULT.to_owned()],
        )
        .expect("default tool_call_result binding is valid"),
        SensitiveFieldBinding::new(
            SensitiveField::RetrievalDocuments,
            vec![GEN_AI_RETRIEVAL_DOCUMENTS.to_owned()],
        )
        .expect("default retrieval_documents binding is valid"),
    ]
}

/// Shared static default span history binding reused across unstamped `HistoryRegion` calls.
static DEFAULT_SPAN_HISTORY_BINDING: LazyLock<HistoryBinding> = LazyLock::new(|| {
    span_history_binding(
        None,
        DEFAULT_SPAN_HISTORY_COLUMN,
        vec![
            FieldBinding::new(
                LogicalField::Input,
                vec![DEFAULT_INPUT_MESSAGES_KEY.to_owned()],
                HistoryShape::GenAiMessages,
            )
            .expect("default input binding is valid"),
            FieldBinding::new(
                LogicalField::Output,
                vec![DEFAULT_OUTPUT_MESSAGES_KEY.to_owned()],
                HistoryShape::GenAiMessages,
            )
            .expect("default output binding is valid"),
        ],
    )
    .expect("default span history binding is valid against SPAN_FIELDS")
});

/// Borrow the immutable static default OTel `GenAI` span history binding without allocating.
#[must_use]
pub(crate) fn default_span_history_binding_ref() -> &'static HistoryBinding {
    &DEFAULT_SPAN_HISTORY_BINDING
}

/// Build the default OTel `GenAI` span history binding on `attributes` (unstamped).
///
/// # Panics
///
/// Never panics: the static default column and key names satisfy [`HistoryBinding::new`].
#[must_use]
pub fn default_span_history_binding() -> HistoryBinding {
    DEFAULT_SPAN_HISTORY_BINDING.clone()
}

/// Build and validate a span history binding against [`SPAN_FIELDS`], attaching default
/// OTel `GenAI` sensitive field mappings.
///
/// `containing_column` must name a declared [`CanonicalType::Variant`] column in
/// [`SPAN_FIELDS`].
///
/// # Errors
///
/// Returns [`HistoryError::Input`] when `containing_column` is not a Variant column in
/// [`SPAN_FIELDS`] or when [`HistoryBinding::new`] / [`HistoryBinding::with_sensitive_fields`]
/// rejects `containing_field_id` or `fields`.
pub fn span_history_binding(
    containing_field_id: Option<i32>,
    containing_column: &str,
    fields: Vec<FieldBinding>,
) -> Result<HistoryBinding, HistoryError> {
    span_history_binding_with_sensitive(
        containing_field_id,
        containing_column,
        fields,
        default_sensitive_fields(),
    )
}

/// Build and validate a span history binding with explicit sensitive attribute path mappings.
///
/// # Errors
///
/// Returns [`HistoryError::Input`] when `containing_column` is not a Variant column in
/// [`SPAN_FIELDS`] or when [`HistoryBinding::new`] / [`HistoryBinding::with_sensitive_fields`]
/// rejects `containing_field_id`, `fields`, or `sensitive_fields`.
pub fn span_history_binding_with_sensitive(
    containing_field_id: Option<i32>,
    containing_column: &str,
    fields: Vec<FieldBinding>,
    sensitive_fields: Vec<SensitiveFieldBinding>,
) -> Result<HistoryBinding, HistoryError> {
    let valid_column = SPAN_FIELDS
        .iter()
        .any(|field| field.name == containing_column && field.ty == CanonicalType::Variant);
    if !valid_column {
        return Err(HistoryError::Input {
            detail: "containing column is not a Variant column in SPAN_FIELDS",
        });
    }
    HistoryBinding::new(containing_field_id, containing_column, fields)?
        .with_sensitive_fields(sensitive_fields)
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_INPUT_MESSAGES_KEY, DEFAULT_OUTPUT_MESSAGES_KEY, DEFAULT_SPAN_HISTORY_COLUMN,
        GEN_AI_RETRIEVAL_DOCUMENTS, GEN_AI_SYSTEM_INSTRUCTIONS, GEN_AI_TOOL_CALL_ARGUMENTS,
        GEN_AI_TOOL_CALL_RESULT, default_span_history_binding, span_history_binding,
    };
    use crate::vortex::variant::history::{
        FieldBinding, HistoryError, HistoryShape, LogicalField, SensitiveField,
    };

    /// Default span binding selects OTel GenAI keys under `attributes`.
    ///
    /// # Panics
    ///
    /// Panics if binding field assertions fail.
    #[test]
    fn default_binding_maps_otel_keys() {
        let binding = default_span_history_binding();
        assert_eq!(binding.containing_field_id(), None);
        assert_eq!(binding.containing_column(), DEFAULT_SPAN_HISTORY_COLUMN);
        assert_eq!(binding.fields().len(), 2);
        assert_eq!(binding.fields()[0].logical_field(), LogicalField::Input);
        assert_eq!(binding.fields()[0].path(), &[DEFAULT_INPUT_MESSAGES_KEY]);
        assert_eq!(binding.fields()[1].logical_field(), LogicalField::Output);
        assert_eq!(binding.fields()[1].path(), &[DEFAULT_OUTPUT_MESSAGES_KEY]);
        assert_eq!(binding.sensitive_fields().len(), 4);
        assert_eq!(
            binding.sensitive_fields()[0].sensitive_field(),
            SensitiveField::SystemInstructions
        );
        assert_eq!(
            binding.sensitive_fields()[0].path(),
            &[GEN_AI_SYSTEM_INSTRUCTIONS]
        );
        assert_eq!(
            binding.sensitive_fields()[1].path(),
            &[GEN_AI_TOOL_CALL_ARGUMENTS]
        );
        assert_eq!(
            binding.sensitive_fields()[2].path(),
            &[GEN_AI_TOOL_CALL_RESULT]
        );
        assert_eq!(
            binding.sensitive_fields()[3].path(),
            &[GEN_AI_RETRIEVAL_DOCUMENTS]
        );
    }

    /// Custom span bindings validate against `SPAN_FIELDS` Variant columns.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction or validation assertions fail.
    #[test]
    fn custom_binding_validates_variant_column_in_span_fields() {
        let fields = vec![
            FieldBinding::new(
                LogicalField::Input,
                vec!["custom".into(), "prompt".into()],
                HistoryShape::GenAiMessages,
            )
            .expect("field"),
        ];

        let ok = span_history_binding(Some(14), "attributes", fields.clone()).expect("attributes");
        assert_eq!(ok.containing_field_id(), Some(14));

        let resource_ok = span_history_binding(Some(21), "resource_attributes", fields.clone())
            .expect("resource");
        assert_eq!(resource_ok.containing_column(), "resource_attributes");

        assert!(matches!(
            span_history_binding(None, "name", fields.clone()),
            Err(HistoryError::Input { .. })
        ));
        assert!(matches!(
            span_history_binding(None, "events", fields.clone()),
            Err(HistoryError::Input { .. })
        ));
        assert!(matches!(
            span_history_binding(None, "nonexistent", fields),
            Err(HistoryError::Input { .. })
        ));
    }
}
