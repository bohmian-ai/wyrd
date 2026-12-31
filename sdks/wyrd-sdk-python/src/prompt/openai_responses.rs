//! Read-only `wyrd.prompt` views of `OpenAI` Responses requests and responses.
//!
//! Every view shares its request or response behind one `Arc` and finds its own
//! part on access, except an input item, which is copied out. A parent builds a
//! nested view only after seeing that its part exists, and nothing can change a
//! shared request or response. That is the invariant behind each
//! `expect("guarded")` and `unreachable!()` here: no Python call reaches one.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::PyModule;
use skald_prompt::python::PyProviderResponse;
use skald_prompt::wire::openai_responses::{
    OpenAiReasoning, OpenAiReasoningSummary, OpenAiResponseContentPart, OpenAiResponseItem,
    OpenAiResponsesAllowedToolsChoice, OpenAiResponsesAllowedToolsKind,
    OpenAiResponsesAllowedToolsMode, OpenAiResponsesCustomToolChoice,
    OpenAiResponsesCustomToolFormat, OpenAiResponsesFunctionToolChoice,
    OpenAiResponsesFunctionToolKind, OpenAiResponsesGrammar, OpenAiResponsesGrammarSyntax,
    OpenAiResponsesHostedToolChoice, OpenAiResponsesHostedToolKind,
    OpenAiResponsesInputTokensDetails, OpenAiResponsesMcpToolChoice, OpenAiResponsesMcpToolKind,
    OpenAiResponsesNamespaceTool, OpenAiResponsesOutputTokensDetails, OpenAiResponsesRequest,
    OpenAiResponsesSettings, OpenAiResponsesText, OpenAiResponsesTool, OpenAiResponsesToolChoice,
    OpenAiResponsesToolChoiceMode, OpenAiResponsesUsage, OpenAiTextResponseFormat,
};
use skald_prompt::wire::{ProviderRequest, ProviderResponse};
use skald_prompt::{PromptBuilderError, PyProviderRequest};
use wyrd_utils::py::WyrdPyResult;

/// The refusal of an accessor for variant `expected` on a value holding `actual`.
fn wrong_variant(expected: &str, actual: &str) -> PromptBuilderError {
    PromptBuilderError::WrongVariant {
        expected: expected.to_owned(),
        actual: actual.to_owned(),
    }
}

/// Read-only view of an `OpenAI` Responses request.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponsesRequest")]
pub(crate) struct PyOpenAiResponsesRequest {
    /// The request this views.
    inner: Arc<ProviderRequest>,
}

impl PyOpenAiResponsesRequest {
    /// View `inner`, which must be an `OpenAI` Responses value.
    fn new(inner: Arc<ProviderRequest>) -> Self {
        Self { inner }
    }

    /// The viewed request.
    fn req(&self) -> &OpenAiResponsesRequest {
        match self.inner.as_ref() {
            ProviderRequest::OpenAiResponses(r) => r,
            _ => unreachable!(),
        }
    }
}

#[pymethods]
impl PyOpenAiResponsesRequest {
    /// The `model` field.
    #[getter]
    fn model(&self) -> &str {
        &self.req().model
    }

    /// Input items; text shorthand input is shown as its one user message.
    #[getter]
    fn input(&self) -> Vec<PyOpenAiResponseItem> {
        self.req()
            .input
            .items()
            .iter()
            .map(|item| PyOpenAiResponseItem {
                value: item.clone(),
            })
            .collect()
    }

    /// The `instructions` system text, or `None` when unset.
    #[getter]
    fn instructions(&self) -> Option<&str> {
        self.req().instructions.as_deref()
    }

    /// The `text` output configuration, or `None` when unset.
    #[getter]
    fn text(&self) -> Option<PyOpenAiResponsesText> {
        self.req().text.as_ref().map(|_| PyOpenAiResponsesText {
            inner: Arc::clone(&self.inner),
        })
    }

    /// The `tools` list, empty when unset.
    #[getter]
    fn tools(&self) -> Vec<PyOpenAiResponsesTool> {
        let n = self.req().tools.as_ref().map_or(0, Vec::len);
        (0..n)
            .map(|i| PyOpenAiResponsesTool {
                inner: Arc::clone(&self.inner),
                index: i,
            })
            .collect()
    }

    /// The `tool_choice`, or `None` when unset.
    #[getter]
    fn tool_choice(&self) -> Option<PyOpenAiResponsesToolChoice> {
        self.req()
            .tool_choice
            .as_ref()
            .map(|_| PyOpenAiResponsesToolChoice {
                inner: Arc::clone(&self.inner),
            })
    }

    /// The `parallel_tool_calls` flag, or `None` when unset.
    #[getter]
    fn parallel_tool_calls(&self) -> Option<bool> {
        self.req().parallel_tool_calls
    }

    /// The `previous_response_id` this request continues, or `None`.
    #[getter]
    fn previous_response_id(&self) -> Option<&str> {
        self.req().previous_response_id.as_deref()
    }

    /// The `stream` flag, or `None` when unset.
    #[getter]
    fn stream(&self) -> Option<bool> {
        self.req().stream
    }

    /// The generation settings sent with the request.
    #[getter]
    fn settings(&self) -> PyOpenAiResponsesSettings {
        PyOpenAiResponsesSettings {
            inner: Arc::clone(&self.inner),
        }
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        format!("OpenAiResponsesRequest(model={:?})", self.req().model)
    }
}

/// Generation settings of an `OpenAI` Responses request.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponsesSettings")]
struct PyOpenAiResponsesSettings {
    /// The request this views.
    inner: Arc<ProviderRequest>,
}

impl PyOpenAiResponsesSettings {
    /// The viewed settings.
    fn s(&self) -> &OpenAiResponsesSettings {
        match self.inner.as_ref() {
            ProviderRequest::OpenAiResponses(r) => &r.settings,
            _ => unreachable!(),
        }
    }
}

#[pymethods]
impl PyOpenAiResponsesSettings {
    /// The sampling `temperature`, or `None` when unset.
    #[getter]
    fn temperature(&self) -> Option<f32> {
        self.s().temperature
    }

    /// The nucleus sampling `top_p`, or `None` when unset.
    #[getter]
    fn top_p(&self) -> Option<f32> {
        self.s().top_p
    }

    /// The `max_output_tokens` limit, or `None` when unset.
    #[getter]
    fn max_output_tokens(&self) -> Option<u32> {
        self.s().max_output_tokens
    }

    /// The `reasoning` configuration, or `None` when unset.
    #[getter]
    fn reasoning(&self) -> Option<PyOpenAiReasoning> {
        self.s().reasoning.as_ref().map(|_| PyOpenAiReasoning {
            inner: Arc::clone(&self.inner),
        })
    }

    /// The `store` flag, or `None` when unset.
    #[getter]
    fn store(&self) -> Option<bool> {
        self.s().store
    }

    /// The request `metadata`, or `None` when unset.
    ///
    /// # Errors
    ///
    /// Returns a Wyrd error when Python conversion fails.
    #[getter]
    fn metadata(&self, py: Python<'_>) -> WyrdPyResult<Option<Py<PyAny>>> {
        self.s()
            .metadata
            .as_ref()
            .map(|m| {
                wyrd_utils::py::json_to_pyobject(py, &serde_json::Value::Object(m.clone()))
                    .map_err(Into::into)
            })
            .transpose()
    }

    /// Provider fields Wyrd does not model, passed through unchanged.
    ///
    /// # Errors
    ///
    /// Returns a Wyrd error when Python conversion fails.
    #[getter]
    fn extra(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        wyrd_utils::py::json_to_pyobject(py, &serde_json::Value::Object(self.s().extra.clone()))
            .map_err(Into::into)
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        "OpenAiResponsesSettings".to_owned()
    }
}

/// The `text` output configuration of an `OpenAI` Responses request.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponsesText")]
struct PyOpenAiResponsesText {
    /// The request this views.
    inner: Arc<ProviderRequest>,
}

impl PyOpenAiResponsesText {
    /// The viewed value.
    fn t(&self) -> &OpenAiResponsesText {
        match self.inner.as_ref() {
            ProviderRequest::OpenAiResponses(r) => r.text.as_ref().expect("guarded"),
            _ => unreachable!(),
        }
    }
}

#[pymethods]
impl PyOpenAiResponsesText {
    /// `"text"`, `"json_object"`, or `"json_schema"`; `None` when unset.
    #[getter]
    fn format_kind(&self) -> Option<&'static str> {
        self.t().format.as_ref().map(|f| match f {
            OpenAiTextResponseFormat::Text => "text",
            OpenAiTextResponseFormat::JsonObject => "json_object",
            OpenAiTextResponseFormat::JsonSchema { .. } => "json_schema",
        })
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        "OpenAiResponsesText".to_owned()
    }
}

/// The `reasoning` configuration of an `OpenAI` Responses request.
#[pyclass(module = "wyrd.prompt", name = "OpenAiReasoning")]
struct PyOpenAiReasoning {
    /// The request this views.
    inner: Arc<ProviderRequest>,
}

impl PyOpenAiReasoning {
    /// The viewed reasoning configuration.
    fn r(&self) -> &OpenAiReasoning {
        match self.inner.as_ref() {
            ProviderRequest::OpenAiResponses(r) => r.settings.reasoning.as_ref().expect("guarded"),
            _ => unreachable!(),
        }
    }
}

#[pymethods]
impl PyOpenAiReasoning {
    /// `"none"`, `"minimal"`, `"low"`, `"medium"`, `"high"`, or `"xhigh"`.
    #[getter]
    fn effort(&self) -> Option<&'static str> {
        use skald_prompt::wire::openai_responses::OpenAiReasoningEffort as RE;
        self.r().effort.as_ref().map(|e| match e {
            RE::None => "none",
            RE::Minimal => "minimal",
            RE::Low => "low",
            RE::Medium => "medium",
            RE::High => "high",
            RE::Xhigh => "xhigh",
        })
    }

    /// `"auto"`, `"concise"`, or `"detailed"`; `None` when unset.
    #[getter]
    fn summary(&self) -> Option<&'static str> {
        self.r().summary.as_ref().map(|s| match s {
            OpenAiReasoningSummary::Auto => "auto",
            OpenAiReasoningSummary::Concise => "concise",
            OpenAiReasoningSummary::Detailed => "detailed",
        })
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        "OpenAiReasoning".to_owned()
    }
}

/// The `tool_choice` of an `OpenAI` Responses request.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponsesToolChoice")]
struct PyOpenAiResponsesToolChoice {
    /// The request this views.
    inner: Arc<ProviderRequest>,
}

impl PyOpenAiResponsesToolChoice {
    /// The viewed choice.
    fn c(&self) -> &OpenAiResponsesToolChoice {
        match self.inner.as_ref() {
            ProviderRequest::OpenAiResponses(r) => r.tool_choice.as_ref().expect("guarded"),
            _ => unreachable!(),
        }
    }
}

#[pymethods]
impl PyOpenAiResponsesToolChoice {
    /// `"mode"`, `"allowed"`, `"hosted"`, `"function"`, `"mcp"`, `"custom"`, `"apply_patch"`, or `"shell"`.
    #[getter]
    fn kind(&self) -> &'static str {
        match self.c() {
            OpenAiResponsesToolChoice::Mode(_) => "mode",
            OpenAiResponsesToolChoice::Allowed(_) => "allowed",
            OpenAiResponsesToolChoice::Hosted(_) => "hosted",
            OpenAiResponsesToolChoice::Function(_) => "function",
            OpenAiResponsesToolChoice::Mcp(_) => "mcp",
            OpenAiResponsesToolChoice::Custom(_) => "custom",
            OpenAiResponsesToolChoice::ApplyPatch(_) => "apply_patch",
            OpenAiResponsesToolChoice::Shell(_) => "shell",
        }
    }

    /// Return `"none"`, `"auto"`, or `"required"` for a `"mode"` choice.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_mode(&self) -> WyrdPyResult<&'static str> {
        match self.c() {
            OpenAiResponsesToolChoice::Mode(m) => Ok(match m {
                OpenAiResponsesToolChoiceMode::None => "none",
                OpenAiResponsesToolChoiceMode::Auto => "auto",
                OpenAiResponsesToolChoiceMode::Required => "required",
            }),
            _ => Err(wrong_variant("mode", self.kind()).into()),
        }
    }

    /// Return a `"hosted"` choice.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_hosted(&self) -> WyrdPyResult<PyOpenAiResponsesHostedToolChoice> {
        match self.c() {
            OpenAiResponsesToolChoice::Hosted(_) => Ok(PyOpenAiResponsesHostedToolChoice {
                inner: Arc::clone(&self.inner),
            }),
            _ => Err(wrong_variant("hosted", self.kind()).into()),
        }
    }

    /// Return a `"function"` choice.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_function_choice(&self) -> WyrdPyResult<PyOpenAiResponsesFunctionToolChoice> {
        match self.c() {
            OpenAiResponsesToolChoice::Function(_) => Ok(PyOpenAiResponsesFunctionToolChoice {
                inner: Arc::clone(&self.inner),
            }),
            _ => Err(wrong_variant("function", self.kind()).into()),
        }
    }

    /// Return an `"allowed"` choice.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_allowed(&self) -> WyrdPyResult<PyOpenAiResponsesAllowedToolsChoice> {
        match self.c() {
            OpenAiResponsesToolChoice::Allowed(_) => Ok(PyOpenAiResponsesAllowedToolsChoice {
                inner: Arc::clone(&self.inner),
            }),
            _ => Err(wrong_variant("allowed", self.kind()).into()),
        }
    }

    /// Return an `"mcp"` choice.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_mcp(&self) -> WyrdPyResult<PyOpenAiResponsesMcpToolChoice> {
        match self.c() {
            OpenAiResponsesToolChoice::Mcp(_) => Ok(PyOpenAiResponsesMcpToolChoice {
                inner: Arc::clone(&self.inner),
            }),
            _ => Err(wrong_variant("mcp", self.kind()).into()),
        }
    }

    /// Return a `"custom"` choice.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_custom_choice(&self) -> WyrdPyResult<PyOpenAiResponsesCustomToolChoice> {
        match self.c() {
            OpenAiResponsesToolChoice::Custom(_) => Ok(PyOpenAiResponsesCustomToolChoice {
                inner: Arc::clone(&self.inner),
            }),
            _ => Err(wrong_variant("custom", self.kind()).into()),
        }
    }

    /// Return an `"apply_patch"` choice.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_apply_patch(&self) -> WyrdPyResult<PyOpenAiResponsesApplyPatchToolChoice> {
        match self.c() {
            OpenAiResponsesToolChoice::ApplyPatch(_) => Ok(PyOpenAiResponsesApplyPatchToolChoice),
            _ => Err(wrong_variant("apply_patch", self.kind()).into()),
        }
    }

    /// Return a `"shell"` choice.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_shell(&self) -> WyrdPyResult<PyOpenAiResponsesShellToolChoice> {
        match self.c() {
            OpenAiResponsesToolChoice::Shell(_) => Ok(PyOpenAiResponsesShellToolChoice),
            _ => Err(wrong_variant("shell", self.kind()).into()),
        }
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        format!("OpenAiResponsesToolChoice(kind={:?})", self.kind())
    }
}

/// Declare a view of the request's `tool_choice` when it holds `$variant`.
macro_rules! simple_responses_choice {
    ($(#[$doc:meta])* $name:ident, $py_name:literal, $variant:ident, $inner_ty:ident) => {
        $(#[$doc])*
        #[pyclass(module = "wyrd.prompt", name = $py_name)]
        struct $name {
            /// The request holding the choice.
            inner: Arc<ProviderRequest>,
        }
        impl $name {
            /// The viewed choice.
            fn c(&self) -> &$inner_ty {
                match self.inner.as_ref() {
                    ProviderRequest::OpenAiResponses(r) => {
                        match r.tool_choice.as_ref().expect("guarded") {
                            OpenAiResponsesToolChoice::$variant(c) => c,
                            _ => unreachable!(),
                        }
                    }
                    _ => unreachable!(),
                }
            }
        }
    };
}

simple_responses_choice!(
    /// A `tool_choice` that limits the model to a subset of tools.
    PyOpenAiResponsesAllowedToolsChoice,
    "OpenAiResponsesAllowedToolsChoice",
    Allowed,
    OpenAiResponsesAllowedToolsChoice
);
#[pymethods]
impl PyOpenAiResponsesAllowedToolsChoice {
    /// Always `"allowed_tools"`.
    #[getter]
    fn kind(&self) -> &'static str {
        match self.c().kind {
            OpenAiResponsesAllowedToolsKind::AllowedTools => "allowed_tools",
        }
    }

    /// `"auto"` or `"required"`.
    #[getter]
    fn mode(&self) -> &'static str {
        match self.c().mode {
            OpenAiResponsesAllowedToolsMode::Auto => "auto",
            OpenAiResponsesAllowedToolsMode::Required => "required",
        }
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        "OpenAiResponsesAllowedToolsChoice".to_owned()
    }
}

simple_responses_choice!(
    /// A `tool_choice` that forces one `OpenAI`-hosted tool.
    PyOpenAiResponsesHostedToolChoice,
    "OpenAiResponsesHostedToolChoice",
    Hosted,
    OpenAiResponsesHostedToolChoice
);
#[pymethods]
impl PyOpenAiResponsesHostedToolChoice {
    /// The hosted tool type, such as `"file_search"` or `"code_interpreter"`.
    #[getter]
    fn kind(&self) -> &'static str {
        match self.c().kind {
            OpenAiResponsesHostedToolKind::FileSearch => "file_search",
            OpenAiResponsesHostedToolKind::WebSearchPreview => "web_search_preview",
            OpenAiResponsesHostedToolKind::Computer => "computer",
            OpenAiResponsesHostedToolKind::ComputerUsePreview => "computer_use_preview",
            OpenAiResponsesHostedToolKind::ComputerUse => "computer_use",
            OpenAiResponsesHostedToolKind::WebSearchPreview20250311 => {
                "web_search_preview_2025_03_11"
            }
            OpenAiResponsesHostedToolKind::ImageGeneration => "image_generation",
            OpenAiResponsesHostedToolKind::CodeInterpreter => "code_interpreter",
        }
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        format!("OpenAiResponsesHostedToolChoice(kind={:?})", self.kind())
    }
}

simple_responses_choice!(
    /// A `tool_choice` that forces one function tool.
    PyOpenAiResponsesFunctionToolChoice,
    "OpenAiResponsesFunctionToolChoice",
    Function,
    OpenAiResponsesFunctionToolChoice
);
#[pymethods]
impl PyOpenAiResponsesFunctionToolChoice {
    /// Always `"function"`.
    #[getter]
    fn kind(&self) -> &'static str {
        match self.c().kind {
            OpenAiResponsesFunctionToolKind::Function => "function",
        }
    }

    /// The forced function `name`.
    #[getter]
    fn name(&self) -> &str {
        &self.c().name
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        format!(
            "OpenAiResponsesFunctionToolChoice(name={:?})",
            self.c().name
        )
    }
}

simple_responses_choice!(
    /// A `tool_choice` that forces a tool on one MCP server.
    PyOpenAiResponsesMcpToolChoice,
    "OpenAiResponsesMcpToolChoice",
    Mcp,
    OpenAiResponsesMcpToolChoice
);
#[pymethods]
impl PyOpenAiResponsesMcpToolChoice {
    /// Always `"mcp"`.
    #[getter]
    fn kind(&self) -> &'static str {
        match self.c().kind {
            OpenAiResponsesMcpToolKind::Mcp => "mcp",
        }
    }

    /// The MCP `server_label`.
    #[getter]
    fn server_label(&self) -> &str {
        &self.c().server_label
    }

    /// The forced tool `name`, or `None` for any tool on the server.
    #[getter]
    fn name(&self) -> Option<&str> {
        self.c().name.as_deref()
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        "OpenAiResponsesMcpToolChoice".to_owned()
    }
}

simple_responses_choice!(
    /// A `tool_choice` that forces one custom tool.
    PyOpenAiResponsesCustomToolChoice,
    "OpenAiResponsesCustomToolChoice",
    Custom,
    OpenAiResponsesCustomToolChoice
);
#[pymethods]
impl PyOpenAiResponsesCustomToolChoice {
    /// Always `"custom"`.
    #[getter]
    fn kind(&self) -> &'static str {
        match self.c().kind {
            skald_prompt::wire::openai_responses::OpenAiResponsesCustomToolKind::Custom => "custom",
        }
    }

    /// The forced custom tool `name`.
    #[getter]
    fn name(&self) -> &str {
        &self.c().name
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        format!("OpenAiResponsesCustomToolChoice(name={:?})", self.c().name)
    }
}

/// A `tool_choice` that forces the `apply_patch` tool.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponsesApplyPatchToolChoice")]
struct PyOpenAiResponsesApplyPatchToolChoice;
#[pymethods]
impl PyOpenAiResponsesApplyPatchToolChoice {
    /// Always `"apply_patch"`.
    #[getter]
    fn kind(&self) -> &'static str {
        "apply_patch"
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        "OpenAiResponsesApplyPatchToolChoice".to_owned()
    }
}

/// A `tool_choice` that forces the `shell` tool.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponsesShellToolChoice")]
struct PyOpenAiResponsesShellToolChoice;
#[pymethods]
impl PyOpenAiResponsesShellToolChoice {
    /// Always `"shell"`.
    #[getter]
    fn kind(&self) -> &'static str {
        "shell"
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        "OpenAiResponsesShellToolChoice".to_owned()
    }
}

/// Python projection of one `OpenAI` Responses input item.
///
/// Owns a copy of the item rather than indexing the shared request, because
/// text shorthand input has no stored item: `OpenAiResponsesRequest.input`
/// materializes it as one user message, so every returned item stays valid
/// independently of the request it came from.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponseItem")]
struct PyOpenAiResponseItem {
    /// The item, copied out of the request because text shorthand input has no
    /// stored item to index.
    value: OpenAiResponseItem,
}

impl PyOpenAiResponseItem {
    /// The wrapped item.
    fn i(&self) -> &OpenAiResponseItem {
        &self.value
    }
}

#[pymethods]
impl PyOpenAiResponseItem {
    /// `"message"`, `"function_call"`, `"function_call_output"`, `"reasoning"`,
    /// `"input_file"`, `"input_image"`, or `"compaction"`.
    #[getter]
    fn kind(&self) -> &'static str {
        match self.i() {
            OpenAiResponseItem::Message { .. } => "message",
            OpenAiResponseItem::FunctionCall { .. } => "function_call",
            OpenAiResponseItem::FunctionCallOutput { .. } => "function_call_output",
            OpenAiResponseItem::Reasoning { .. } => "reasoning",
            OpenAiResponseItem::InputFile { .. } => "input_file",
            OpenAiResponseItem::InputImage { .. } => "input_image",
            OpenAiResponseItem::Compaction { .. } => "compaction",
        }
    }

    /// Return the `role` of a `"message"` item.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_message_role(&self) -> WyrdPyResult<String> {
        match self.i() {
            OpenAiResponseItem::Message { role, .. } => Ok(role.clone()),
            _ => Err(wrong_variant("message", self.kind()).into()),
        }
    }

    /// Return the function `name` of a `"function_call"` item.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_function_call_name(&self) -> WyrdPyResult<String> {
        match self.i() {
            OpenAiResponseItem::FunctionCall { name, .. } => Ok(name.clone()),
            _ => Err(wrong_variant("function_call", self.kind()).into()),
        }
    }

    /// Returns the namespace of a `function_call` item, `None` for an ordinary
    /// function.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] when the item
    /// is not a `function_call`.
    fn as_function_call_namespace(&self) -> WyrdPyResult<Option<String>> {
        match self.i() {
            OpenAiResponseItem::FunctionCall { namespace, .. } => Ok(namespace.clone()),
            _ => Err(wrong_variant("function_call", self.kind()).into()),
        }
    }

    /// Return the JSON `arguments` string of a `"function_call"` item.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_function_call_arguments(&self) -> WyrdPyResult<String> {
        match self.i() {
            OpenAiResponseItem::FunctionCall { arguments, .. } => Ok(arguments.clone()),
            _ => Err(wrong_variant("function_call", self.kind()).into()),
        }
    }

    /// Returns a `function_call_output` item's result as text.
    ///
    /// A text result is returned as sent. A content-parts result is projected
    /// to the concatenated text of its `input_text` and `output_text` parts, in
    /// order and with no separator; non-text parts are omitted. The item keeps
    /// the form it was sent in.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] when the item
    /// is not a `function_call_output`.
    fn as_function_call_output(&self) -> WyrdPyResult<String> {
        match self.i() {
            OpenAiResponseItem::FunctionCallOutput { output, .. } => Ok(output.text().into_owned()),
            _ => Err(wrong_variant("function_call_output", self.kind()).into()),
        }
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        format!("OpenAiResponseItem(kind={:?})", self.kind())
    }
}

/// One content part of an `OpenAI` Responses message item.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponseContentPart")]
struct PyOpenAiResponseContentPart {
    /// The wrapped part.
    value: OpenAiResponseContentPart,
}

#[pymethods]
impl PyOpenAiResponseContentPart {
    /// The part's wire `type`.
    #[getter]
    fn kind(&self) -> &'static str {
        match &self.value {
            OpenAiResponseContentPart::InputText { .. } => "input_text",
            OpenAiResponseContentPart::OutputText { .. } => "output_text",
            OpenAiResponseContentPart::InputImage { .. } => "input_image",
            OpenAiResponseContentPart::InputFile { .. } => "input_file",
        }
    }

    /// Return the text of an `input_text` or `output_text` part.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_text(&self) -> WyrdPyResult<String> {
        match &self.value {
            OpenAiResponseContentPart::InputText { text }
            | OpenAiResponseContentPart::OutputText { text } => Ok(text.clone()),
            _ => Err(wrong_variant("text", self.kind()).into()),
        }
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        format!("OpenAiResponseContentPart(kind={:?})", self.kind())
    }
}

/// One entry of an `OpenAI` Responses request's `tools`.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponsesTool")]
struct PyOpenAiResponsesTool {
    /// The request this views.
    inner: Arc<ProviderRequest>,
    /// Position of the tool in the request's `tools`.
    index: usize,
}

impl PyOpenAiResponsesTool {
    /// The viewed value.
    fn t(&self) -> &OpenAiResponsesTool {
        match self.inner.as_ref() {
            ProviderRequest::OpenAiResponses(r) => &r.tools.as_ref().expect("guarded")[self.index],
            _ => unreachable!(),
        }
    }
}

#[pymethods]
impl PyOpenAiResponsesTool {
    /// The tool's wire `type`.
    #[getter]
    fn kind(&self) -> &'static str {
        match self.t() {
            OpenAiResponsesTool::Function(_) => "function",
            OpenAiResponsesTool::Namespace { .. } => "namespace",
            OpenAiResponsesTool::WebSearchPreview {} => "web_search_preview",
            OpenAiResponsesTool::FileSearch { .. } => "file_search",
            OpenAiResponsesTool::CodeInterpreter {} => "code_interpreter",
            OpenAiResponsesTool::ImageGeneration {} => "image_generation",
            OpenAiResponsesTool::Mcp { .. } => "mcp",
            OpenAiResponsesTool::Custom { .. } => "custom",
        }
    }

    /// Returns the name of a `function` tool.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] when the tool
    /// is not a `function`.
    fn as_function_name(&self) -> WyrdPyResult<String> {
        match self.t() {
            OpenAiResponsesTool::Function(function) => Ok(function.name.clone()),
            _ => Err(wrong_variant("function", self.kind()).into()),
        }
    }

    /// Returns the name of a `namespace` tool.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] when the tool
    /// is not a `namespace`.
    fn as_namespace_name(&self) -> WyrdPyResult<String> {
        match self.t() {
            OpenAiResponsesTool::Namespace { name, .. } => Ok(name.clone()),
            _ => Err(wrong_variant("namespace", self.kind()).into()),
        }
    }

    /// Returns the names of a `namespace` tool's functions, in declared order
    /// and without the namespace.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] when the tool
    /// is not a `namespace`.
    fn as_namespace_function_names(&self) -> WyrdPyResult<Vec<String>> {
        match self.t() {
            OpenAiResponsesTool::Namespace { tools, .. } => Ok(tools
                .iter()
                .map(|OpenAiResponsesNamespaceTool::Function(function)| function.name.clone())
                .collect()),
            _ => Err(wrong_variant("namespace", self.kind()).into()),
        }
    }

    /// Return the `server_label` of an `"mcp"` tool.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_mcp_server_label(&self) -> WyrdPyResult<String> {
        match self.t() {
            OpenAiResponsesTool::Mcp { server_label, .. } => Ok(server_label.clone()),
            _ => Err(wrong_variant("mcp", self.kind()).into()),
        }
    }

    /// Return the `name` of a `"custom"` tool.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongVariant`] for any other kind.
    fn as_custom_name(&self) -> WyrdPyResult<String> {
        match self.t() {
            OpenAiResponsesTool::Custom { name, .. } => Ok(name.clone()),
            _ => Err(wrong_variant("custom", self.kind()).into()),
        }
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        format!("OpenAiResponsesTool(kind={:?})", self.kind())
    }
}

/// The grammar constraining a `custom` tool's input.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponsesGrammar")]
struct PyOpenAiResponsesGrammar {
    /// The request this views.
    inner: Arc<ProviderRequest>,
    /// Position of the tool in the request's `tools`.
    tool_index: usize,
}

impl PyOpenAiResponsesGrammar {
    /// The viewed grammar.
    fn g(&self) -> &OpenAiResponsesGrammar {
        match self.inner.as_ref() {
            ProviderRequest::OpenAiResponses(r) => {
                match &r.tools.as_ref().expect("guarded")[self.tool_index] {
                    OpenAiResponsesTool::Custom {
                        format: Some(OpenAiResponsesCustomToolFormat::Grammar { grammar }),
                        ..
                    } => grammar,
                    _ => unreachable!(),
                }
            }
            _ => unreachable!(),
        }
    }
}

#[pymethods]
impl PyOpenAiResponsesGrammar {
    /// The grammar's source.
    #[getter]
    fn definition(&self) -> &str {
        &self.g().definition
    }

    /// `"lark"` or `"regex"`.
    #[getter]
    fn syntax(&self) -> &'static str {
        match self.g().syntax {
            OpenAiResponsesGrammarSyntax::Lark => "lark",
            OpenAiResponsesGrammarSyntax::Regex => "regex",
        }
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        "OpenAiResponsesGrammar".to_owned()
    }
}

/// Read-only view of an `OpenAI` Responses response.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponsesResponse")]
pub(crate) struct PyOpenAiResponsesResponse {
    /// The response this views.
    inner: Arc<ProviderResponse>,
}

impl PyOpenAiResponsesResponse {
    /// View `inner`, which must be an `OpenAI` Responses value.
    fn new(inner: Arc<ProviderResponse>) -> Self {
        Self { inner }
    }

    /// The viewed response.
    fn resp(&self) -> &skald_prompt::wire::openai_responses::OpenAiResponsesResponse {
        match self.inner.as_ref() {
            ProviderResponse::OpenAiResponses(r) => r,
            _ => unreachable!(),
        }
    }
}

#[pymethods]
impl PyOpenAiResponsesResponse {
    /// The response `id`.
    #[getter]
    fn id(&self) -> &str {
        &self.resp().id
    }

    /// The `object` type, `"response"` from `OpenAI`.
    #[getter]
    fn object(&self) -> &str {
        &self.resp().object
    }

    /// The `model` that produced the response.
    #[getter]
    fn model(&self) -> &str {
        &self.resp().model
    }

    /// The response `status`, such as `"completed"` or `"incomplete"`.
    #[getter]
    fn status(&self) -> &str {
        &self.resp().status
    }

    /// The `created_at` Unix timestamp in seconds.
    #[getter]
    fn created_at(&self) -> u64 {
        self.resp().created_at
    }

    /// The `previous_response_id` this response continues, or `None`.
    #[getter]
    fn previous_response_id(&self) -> Option<&str> {
        self.resp().previous_response_id.as_deref()
    }

    /// The token `usage`, or `None` when omitted.
    #[getter]
    fn usage(&self) -> Option<PyOpenAiResponsesUsage> {
        self.resp().usage.as_ref().map(|_| PyOpenAiResponsesUsage {
            inner: Arc::clone(&self.inner),
        })
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        format!(
            "OpenAiResponsesResponse(id={:?}, model={:?})",
            self.resp().id,
            self.resp().model
        )
    }
}

/// The `usage` object of an `OpenAI` Responses response.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponsesUsage")]
struct PyOpenAiResponsesUsage {
    /// The response this views.
    inner: Arc<ProviderResponse>,
}

impl PyOpenAiResponsesUsage {
    /// The viewed usage.
    fn u(&self) -> &OpenAiResponsesUsage {
        match self.inner.as_ref() {
            ProviderResponse::OpenAiResponses(r) => r.usage.as_ref().expect("guarded"),
            _ => unreachable!(),
        }
    }
}

#[pymethods]
impl PyOpenAiResponsesUsage {
    /// The `input_tokens` count.
    #[getter]
    fn input_tokens(&self) -> u64 {
        self.u().input_tokens
    }

    /// The `output_tokens` count.
    #[getter]
    fn output_tokens(&self) -> u64 {
        self.u().output_tokens
    }

    /// The `total_tokens` count.
    #[getter]
    fn total_tokens(&self) -> u64 {
        self.u().total_tokens
    }

    /// The `input_tokens_details`, or `None` when omitted.
    #[getter]
    fn input_tokens_details(&self) -> Option<PyOpenAiResponsesInputTokensDetails> {
        self.u()
            .input_tokens_details
            .as_ref()
            .map(|_| PyOpenAiResponsesInputTokensDetails {
                inner: Arc::clone(&self.inner),
            })
    }

    /// The `output_tokens_details`, or `None` when omitted.
    #[getter]
    fn output_tokens_details(&self) -> Option<PyOpenAiResponsesOutputTokensDetails> {
        self.u()
            .output_tokens_details
            .as_ref()
            .map(|_| PyOpenAiResponsesOutputTokensDetails {
                inner: Arc::clone(&self.inner),
            })
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        "OpenAiResponsesUsage".to_owned()
    }
}

/// The `input_tokens_details` of an `OpenAI` Responses usage.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponsesInputTokensDetails")]
struct PyOpenAiResponsesInputTokensDetails {
    /// The response this views.
    inner: Arc<ProviderResponse>,
}

impl PyOpenAiResponsesInputTokensDetails {
    /// The viewed token details.
    fn d(&self) -> &OpenAiResponsesInputTokensDetails {
        match self.inner.as_ref() {
            ProviderResponse::OpenAiResponses(r) => r
                .usage
                .as_ref()
                .expect("guarded")
                .input_tokens_details
                .as_ref()
                .expect("guarded"),
            _ => unreachable!(),
        }
    }
}

#[pymethods]
impl PyOpenAiResponsesInputTokensDetails {
    /// The `cached_tokens` count.
    #[getter]
    fn cached_tokens(&self) -> u64 {
        self.d().cached_tokens
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        "OpenAiResponsesInputTokensDetails".to_owned()
    }
}

/// The `output_tokens_details` of an `OpenAI` Responses usage.
#[pyclass(module = "wyrd.prompt", name = "OpenAiResponsesOutputTokensDetails")]
struct PyOpenAiResponsesOutputTokensDetails {
    /// The response this views.
    inner: Arc<ProviderResponse>,
}

impl PyOpenAiResponsesOutputTokensDetails {
    /// The viewed token details.
    fn d(&self) -> &OpenAiResponsesOutputTokensDetails {
        match self.inner.as_ref() {
            ProviderResponse::OpenAiResponses(r) => r
                .usage
                .as_ref()
                .expect("guarded")
                .output_tokens_details
                .as_ref()
                .expect("guarded"),
            _ => unreachable!(),
        }
    }
}

#[pymethods]
impl PyOpenAiResponsesOutputTokensDetails {
    /// The `reasoning_tokens` count.
    #[getter]
    fn reasoning_tokens(&self) -> u64 {
        self.d().reasoning_tokens
    }

    /// The class name and what identifies the value, for interactive display.
    fn __repr__(&self) -> String {
        "OpenAiResponsesOutputTokensDetails".to_owned()
    }
}

/// The typed Responses view of `request`, sharing it.
///
/// # Errors
///
/// Returns [`PromptBuilderError::WrongProvider`] for another request format.
#[pyfunction]
#[pyo3(name = "openai_responses")]
fn request_view(request: PyRef<'_, PyProviderRequest>) -> WyrdPyResult<PyOpenAiResponsesRequest> {
    match request.native() {
        ProviderRequest::OpenAiResponses(_) => Ok(PyOpenAiResponsesRequest::new(request.shared())),
        other => Err(wrong_provider(&other.provider()).into()),
    }
}

/// The typed Responses view of `response`, sharing it.
///
/// # Errors
///
/// Returns [`PromptBuilderError::WrongProvider`] for a response of another API.
#[pyfunction]
#[pyo3(name = "openai_responses")]
fn response_view(
    response: PyRef<'_, PyProviderResponse>,
) -> WyrdPyResult<PyOpenAiResponsesResponse> {
    let shared = response.shared();
    match shared.as_ref() {
        ProviderResponse::OpenAiResponses(_) => Ok(PyOpenAiResponsesResponse::new(shared)),
        other => Err(wrong_provider(&other.provider()).into()),
    }
}

/// The refusal of a Responses view over a value of provider `actual`.
fn wrong_provider(actual: &impl std::fmt::Display) -> PromptBuilderError {
    PromptBuilderError::WrongProvider {
        expected: "openai_responses".to_owned(),
        actual: actual.to_string(),
    }
}

/// Register the Responses views on `module`, and add `openai_responses()` to its
/// `ProviderRequest` and `ProviderResponse`, which must already be registered.
///
/// `functools.partialmethod` binds each accessor to its instance, which a native
/// function assigned to a class does not do itself.
///
/// # Errors
///
/// Propagates the Python error from registration or attribute assignment.
pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<PyOpenAiResponsesRequest>()?;
    module.add_class::<PyOpenAiResponsesSettings>()?;
    module.add_class::<PyOpenAiResponsesText>()?;
    module.add_class::<PyOpenAiReasoning>()?;
    module.add_class::<PyOpenAiResponsesToolChoice>()?;
    module.add_class::<PyOpenAiResponsesAllowedToolsChoice>()?;
    module.add_class::<PyOpenAiResponsesHostedToolChoice>()?;
    module.add_class::<PyOpenAiResponsesFunctionToolChoice>()?;
    module.add_class::<PyOpenAiResponsesMcpToolChoice>()?;
    module.add_class::<PyOpenAiResponsesCustomToolChoice>()?;
    module.add_class::<PyOpenAiResponsesApplyPatchToolChoice>()?;
    module.add_class::<PyOpenAiResponsesShellToolChoice>()?;
    module.add_class::<PyOpenAiResponseItem>()?;
    module.add_class::<PyOpenAiResponseContentPart>()?;
    module.add_class::<PyOpenAiResponsesTool>()?;
    module.add_class::<PyOpenAiResponsesGrammar>()?;
    module.add_class::<PyOpenAiResponsesResponse>()?;
    module.add_class::<PyOpenAiResponsesUsage>()?;
    module.add_class::<PyOpenAiResponsesInputTokensDetails>()?;
    module.add_class::<PyOpenAiResponsesOutputTokensDetails>()?;

    let partialmethod = module.py().import("functools")?.getattr("partialmethod")?;
    module.getattr("ProviderRequest")?.setattr(
        "openai_responses",
        partialmethod.call1((wrap_pyfunction!(request_view, module)?,))?,
    )?;
    module.getattr("ProviderResponse")?.setattr(
        "openai_responses",
        partialmethod.call1((wrap_pyfunction!(response_view, module)?,))?,
    )
}
