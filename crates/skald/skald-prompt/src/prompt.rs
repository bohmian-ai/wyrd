//! Prompt wrapper and rendered request wrapper.

use skald_spec::ProviderRequest;
use skald_spec::wire::anthropic_messages::AnthropicMessage;
use skald_spec::wire::google_generate::{GoogleContent, GoogleFunctionResponse, GooglePart};
use skald_spec::wire::openai_chat::{OpenAiChatMessage, OpenAiMessageContent};
use skald_spec::wire::openai_responses::{OpenAiResponseContentPart, OpenAiResponseItem};
use std::sync::Arc;

use crate::error::{PromptBuilderError, PromptBuilderResult};
use crate::messages::{anthropic_text_block, anthropic_tool_result_block, google_text_part};

/// Ergonomic builder wrapper around a native `skald_spec::Prompt`.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "wyrd.prompt", name = "Prompt", skip_from_py_object)
)]
#[derive(Debug, Clone)]
pub struct Prompt {
    pub(crate) inner: skald_spec::Prompt,
    /// Python class retained for structured-output instantiation.
    ///
    /// Set when `Prompt(output=SomeModel)` receives a class. For YAML/card
    /// prompts this is always `None` — the class is bound at the Agent level.
    /// Only present under the `python` feature.
    #[cfg(feature = "python")]
    pub(crate) py_output_cls: Option<Arc<pyo3::Py<pyo3::PyAny>>>,
}

impl PartialEq for Prompt {
    fn eq(&self, other: &Self) -> bool {
        self.inner == other.inner
    }
}

/// Opaque Python wrapper around a rendered native provider request.
///
/// Holds the request behind an `Arc` so that nested pyclasses (`PyOpenAiChatRequest`,
/// `PyOpenAiChatMessage`, etc.) can share the same allocation with zero copies.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "wyrd.prompt", name = "ProviderRequest", skip_from_py_object)
)]
#[derive(Debug, Clone)]
pub struct PyProviderRequest {
    inner: Arc<ProviderRequest>,
}

impl PartialEq for PyProviderRequest {
    fn eq(&self, other: &Self) -> bool {
        *self.inner == *other.inner
    }
}

impl Prompt {
    /// This Prompt with the Wyrd-named response format `named`, such as
    /// `verdict`: the authored form carries the name, and the Prompt compiler
    /// resolves its schema into the native request.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::Skald`] for an unknown name, an invalid
    /// `data` schema, or a request that already sets its own response format.
    pub(crate) fn with_named_response_format(
        mut self,
        named: skald_spec::NamedResponseFormat,
    ) -> PromptBuilderResult<Self> {
        let mut authored = self.inner.authored()?.into_owned();
        authored.response_format = Some(skald_spec::ResponseFormat::Named(named));
        self.inner = wyrd_spec::card::prompt::compile_prompt(&authored)?;
        Ok(self)
    }

    /// Borrow the wrapped native prompt.
    pub const fn native(&self) -> &skald_spec::Prompt {
        &self.inner
    }

    /// Consume the wrapper and return the native prompt.
    pub fn into_native(self) -> skald_spec::Prompt {
        self.inner
    }

    /// Wrap a native prompt.
    pub fn from_native(inner: skald_spec::Prompt) -> Self {
        Self {
            inner,
            #[cfg(feature = "python")]
            py_output_cls: None,
        }
    }

    /// Return the retained Python output class, if one was passed at construction.
    #[cfg(feature = "python")]
    pub fn output_cls(&self) -> Option<&Arc<pyo3::Py<pyo3::PyAny>>> {
        self.py_output_cls.as_ref()
    }

    /// Render declared prompt variables into a native provider request.
    pub fn render_native(&self, vars: &[(&str, &str)]) -> PromptBuilderResult<ProviderRequest> {
        Ok(self.inner.render(vars)?)
    }

    /// Return a copy with native system text applied through
    /// [`skald_spec::Prompt::system_replaced`]: `OpenAI` Chat inserts a
    /// system message, and the other formats replace their system slot.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::UnsupportedRole`] when the request
    /// format has no system slot, and [`PromptBuilderError::Skald`] when
    /// `text` holds a media placeholder.
    pub fn with_system(&self, text: impl Into<String>) -> PromptBuilderResult<Self> {
        let mut prompt = self.clone();
        prompt.inner = match prompt.inner.system_replaced(text.into()) {
            Err(skald_spec::SkaldError::ProviderUnsupported { .. }) => {
                return unsupported_role(&self.inner.request, "system");
            }
            edited => edited?,
        };
        Ok(prompt)
    }

    /// Return a copy with a native user message appended.
    pub fn with_user(&self, text: impl Into<String>) -> PromptBuilderResult<Self> {
        self.with_role_text("user", text)
    }

    /// Return a copy with a native assistant/model message appended.
    pub fn with_assistant(&self, text: impl Into<String>) -> PromptBuilderResult<Self> {
        self.with_role_text("assistant", text)
    }

    /// Return a copy with a native tool-result message appended.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::UnsupportedRole`] when the request
    /// format has no tool-result message, and the errors of [`Prompt::appended`].
    pub fn with_tool_result(
        &self,
        tool_use_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) -> PromptBuilderResult<Self> {
        let tool_use_id = tool_use_id.into();
        let content = content.into();
        self.appended(|request| match request {
            ProviderRequest::OpenAiChatCompletion(request) => {
                let mut message = openai_message("tool", content);
                message.tool_call_id = Some(tool_use_id);
                request.messages.push(message);
                Ok(())
            }
            ProviderRequest::OpenAiResponses(request) => {
                request
                    .input
                    .items_mut()
                    .push(OpenAiResponseItem::FunctionCallOutput {
                        call_id: tool_use_id,
                        output: content.into(),
                    });
                Ok(())
            }
            ProviderRequest::AnthropicMessage(request) => {
                request.messages.push(AnthropicMessage {
                    role: "user".to_owned(),
                    content: vec![anthropic_tool_result_block(tool_use_id, content, is_error)],
                });
                Ok(())
            }
            ProviderRequest::GeminiGenerateContent(request) => {
                request
                    .contents
                    .push(google_tool_result(tool_use_id, &content));
                Ok(())
            }
            other => unsupported_role(other, "tool_result"),
        })
    }

    /// Return a copy with one turn of native content parts appended for
    /// `role`: `value` is one provider content part or an ordered list of
    /// them, in the request format's own wire shape, such as an `OpenAI`
    /// Chat `image_url` part. Like a text turn, `${name}` / `{{name}}` text
    /// in a part becomes a required variable and `${media:name}`
    /// placeholders are recognised for [`skald_spec::Prompt::bind_media`].
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::Validation`] when `value` does not
    /// decode as the format's content parts,
    /// [`PromptBuilderError::UnsupportedRole`] when the format has no
    /// conversation turns, and the errors of [`Prompt::appended`].
    pub fn with_content(&self, role: &str, value: serde_json::Value) -> PromptBuilderResult<Self> {
        self.appended(|request| match request {
            ProviderRequest::OpenAiChatCompletion(request) => {
                let parts = json_parts::<skald_spec::wire::openai_chat::OpenAiContentPart>(value)?;
                request.messages.push(OpenAiChatMessage {
                    role: role.to_owned(),
                    content: Some(OpenAiMessageContent::Parts(parts)),
                    ..Default::default()
                });
                Ok(())
            }
            ProviderRequest::OpenAiResponses(request) => {
                let parts = json_parts::<OpenAiResponseContentPart>(value)?;
                request.input.items_mut().push(OpenAiResponseItem::Message {
                    role: role.to_owned(),
                    content: parts,
                });
                Ok(())
            }
            ProviderRequest::AnthropicMessage(request) => {
                let blocks = json_parts::<
                    skald_spec::wire::anthropic_messages::AnthropicContentBlock,
                >(value)?;
                request.messages.push(AnthropicMessage {
                    role: if role == "assistant" {
                        "assistant".to_owned()
                    } else {
                        "user".to_owned()
                    },
                    content: blocks,
                });
                Ok(())
            }
            ProviderRequest::GeminiGenerateContent(request) => {
                request.contents.push(GoogleContent {
                    role: if role == "assistant" {
                        "model".to_owned()
                    } else {
                        "user".to_owned()
                    },
                    parts: json_parts::<GooglePart>(value)?,
                });
                Ok(())
            }
            other => unsupported_role(other, role),
        })
    }

    /// A copy with conversation turns appended by `append` through
    /// [`skald_spec::Prompt::appended`], which declares only what the new
    /// turns author and keeps the rest of the Prompt's state.
    ///
    /// # Errors
    ///
    /// Returns the error of `append`, and [`PromptBuilderError::Skald`] when
    /// a new system turn holds a media placeholder.
    fn appended(
        &self,
        append: impl FnOnce(&mut ProviderRequest) -> PromptBuilderResult<()>,
    ) -> PromptBuilderResult<Self> {
        let mut prompt = self.clone();
        prompt.inner = prompt.inner.appended(append)?;
        Ok(prompt)
    }

    /// Appends one plain-text turn for `role` in the request's native shape.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::UnsupportedRole`] when the request
    /// format has no conversation turns, and the errors of [`Prompt::appended`].
    fn with_role_text(&self, role: &str, text: impl Into<String>) -> PromptBuilderResult<Self> {
        let text = text.into();
        self.appended(|request| match request {
            ProviderRequest::OpenAiChatCompletion(request) => {
                request.messages.push(openai_message(role, text));
                Ok(())
            }
            ProviderRequest::OpenAiResponses(request) => {
                request.input.items_mut().push(OpenAiResponseItem::Message {
                    role: role.to_owned(),
                    content: vec![if role == "assistant" {
                        OpenAiResponseContentPart::OutputText { text }
                    } else {
                        OpenAiResponseContentPart::InputText { text }
                    }],
                });
                Ok(())
            }
            ProviderRequest::AnthropicMessage(request) => {
                request.messages.push(AnthropicMessage {
                    role: if role == "assistant" {
                        "assistant".to_owned()
                    } else {
                        "user".to_owned()
                    },
                    content: vec![anthropic_text_block(text)],
                });
                Ok(())
            }
            ProviderRequest::GeminiGenerateContent(request) => {
                request.contents.push(google_content(role, text));
                Ok(())
            }
            other => unsupported_role(other, role),
        })
    }
}

impl PyProviderRequest {
    /// Wrap a native provider request, taking ownership.
    pub fn from_native(inner: ProviderRequest) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Wrap a shared Arc to an existing provider request.
    pub fn from_arc(inner: Arc<ProviderRequest>) -> Self {
        Self { inner }
    }

    /// Borrow the wrapped provider request.
    pub fn native(&self) -> &ProviderRequest {
        &self.inner
    }

    /// Consume the wrapper and return the native provider request.
    pub fn into_native(self) -> ProviderRequest {
        Arc::try_unwrap(self.inner).unwrap_or_else(|arc| (*arc).clone())
    }
}

fn openai_message(role: &str, text: String) -> OpenAiChatMessage {
    OpenAiChatMessage {
        role: role.to_owned(),
        content: Some(OpenAiMessageContent::Text(text)),
        ..Default::default()
    }
}

fn google_content(role: &str, text: String) -> GoogleContent {
    GoogleContent {
        role: if role == "assistant" {
            "model".to_owned()
        } else {
            "user".to_owned()
        },
        parts: vec![google_text_part(text)],
    }
}

fn google_tool_result(name: String, content: &str) -> GoogleContent {
    GoogleContent {
        role: "user".to_owned(),
        parts: vec![GooglePart::FunctionResponse {
            function_response: GoogleFunctionResponse {
                id: None,
                name,
                response: serde_json::json!({ "content": content }),
                parts: Vec::new(),
            },
        }],
    }
}

/// Refuses a role edit the request format cannot carry.
///
/// # Errors
///
/// Always returns [`PromptBuilderError::UnsupportedRole`].
fn unsupported_role<T>(request: &ProviderRequest, role: &str) -> PromptBuilderResult<T> {
    Err(PromptBuilderError::UnsupportedRole {
        provider: request.provider().to_string(),
        role: role.to_owned(),
    })
}

/// Builds the error for a typed accessor called on another request format.
#[cfg(feature = "python")]
pub(crate) fn wrong_provider(
    expected: &str,
    actual: skald_spec::ProviderName,
) -> crate::error::PromptBuilderError {
    crate::error::PromptBuilderError::WrongProvider {
        expected: expected.to_owned(),
        actual: actual.to_string(),
    }
}

#[cfg(feature = "python")]
pub(crate) fn wrong_variant(expected: &str, actual: &str) -> crate::error::PromptBuilderError {
    crate::error::PromptBuilderError::WrongVariant {
        expected: expected.to_owned(),
        actual: actual.to_owned(),
    }
}

/// Decode authored native content as one part or an ordered list of parts.
///
/// Native content helpers accept either a single provider part object or an
/// array of them; a single part becomes a one-element list.
///
/// # Errors
/// Returns [`PromptBuilderError::Validation`] (the public
/// `WYRD_PROMPT_400_INVALID`) when the value, or any element, is not a part
/// of type `T`.
fn json_parts<T>(value: serde_json::Value) -> PromptBuilderResult<Vec<T>>
where
    T: serde::de::DeserializeOwned,
{
    if value.is_array() {
        serde_json::from_value(value).map_err(invalid_authored_json)
    } else {
        Ok(vec![
            serde_json::from_value(value).map_err(invalid_authored_json)?,
        ])
    }
}

/// Refuse caller-authored Prompt JSON that does not decode.
///
/// The decode error names the refused field, so it surfaces as the public
/// `WYRD_PROMPT_400_INVALID` rather than the boundary's internal JSON failure,
/// which is reserved for Wyrd's own serialization.
fn invalid_authored_json(error: serde_json::Error) -> PromptBuilderError {
    PromptBuilderError::Validation(error.to_string())
}

#[cfg(feature = "python")]
use crate::python;

#[cfg(feature = "python")]
use {
    crate::builder::{AnthropicOptions, GeminiOptions, OpenAiChatOptions, OpenAiResponsesOptions},
    crate::coerce::{provider_name_from_py, strings_from_py},
    crate::media::PyMediaRef,
    crate::response_format::ResponseFormat,
    crate::settings::{
        PyAnthropicSettings, PyGoogleGenerateSettings, PyOpenAiChatSettings,
        PyOpenAiResponsesSettings, resolve_anthropic_settings, resolve_google_settings,
        resolve_openai_chat_settings, resolve_openai_responses_settings,
    },
    pyo3::{
        IntoPyObjectExt,
        prelude::*,
        types::{PyAny, PyDict, PyList, PyString, PyTuple},
    },
    skald_spec::NamedResponseFormat,
    wyrd_utils::py::WyrdPyResult,
};

#[cfg(feature = "python")]
#[pyo3::pymethods]
impl Prompt {
    /// Build a vendor-native prompt from provider and message inputs.
    #[new]
    #[pyo3(signature = (messages, model, *, provider, system=None, response_format=None, output=None, operation=None, cache=None, model_settings=None))]
    #[allow(
        clippy::too_many_arguments,
        reason = "pyo3 #[new]/#[staticmethod] signature must match the Python API surface; params correspond 1:1 to the exposed Python constructor keyword arguments"
    )]
    pub fn __new__(
        messages: &Bound<'_, PyAny>,
        model: String,
        provider: &Bound<'_, PyAny>,
        system: Option<String>,
        response_format: Option<&Bound<'_, PyAny>>,
        output: Option<&Bound<'_, PyAny>>,
        operation: Option<&str>,
        cache: Option<&Bound<'_, PyAny>>,
        model_settings: Option<&Bound<'_, PyAny>>,
    ) -> WyrdPyResult<Self> {
        let provider = provider_name_from_py(provider)?;
        let (response_format, named) = response_format_from_py(response_format)?;
        let (output, py_output_cls) = output_from_py(output)?;
        let append_messages = !matches!(provider, skald_spec::ProviderName::Custom(_));
        let mut prompt = match provider {
            skald_spec::ProviderName::OpenAi
                if operation
                    .is_some_and(|operation| operation.eq_ignore_ascii_case("responses")) =>
            {
                crate::builder::openai_responses(
                    model,
                    OpenAiResponsesOptions {
                        instructions: system,
                        response_format,
                        output,
                        settings: resolve_openai_responses_settings(model_settings)?,
                        ..OpenAiResponsesOptions::default()
                    },
                )?
            }
            skald_spec::ProviderName::OpenAi => crate::builder::openai_chat(
                model,
                OpenAiChatOptions {
                    system,
                    response_format,
                    output,
                    prompt_cache_key: cache_prompt_key(cache)?,
                    settings: resolve_openai_chat_settings(model_settings)?,
                    ..OpenAiChatOptions::default()
                },
            )?,
            skald_spec::ProviderName::Anthropic => crate::builder::anthropic(
                model,
                AnthropicOptions {
                    system,
                    response_format,
                    output,
                    settings: resolve_anthropic_settings(model_settings)?,
                    ..AnthropicOptions::default()
                },
            )?,
            skald_spec::ProviderName::Google => {
                let options = GeminiOptions {
                    system,
                    response_format,
                    output,
                    settings: resolve_google_settings(model_settings)?,
                    ..GeminiOptions::default()
                };
                crate::builder::gemini(model, options)?
            }
            skald_spec::ProviderName::Vertex => {
                let options = GeminiOptions {
                    system,
                    response_format,
                    output,
                    settings: resolve_google_settings(model_settings)?,
                    ..GeminiOptions::default()
                };
                crate::builder::vertex(model, options)?
            }
            skald_spec::ProviderName::Jev => {
                return Err(PromptBuilderError::Validation(
                    "a jev Prompt declares its native `request`, not messages".to_owned(),
                )
                .into());
            }
            skald_spec::ProviderName::Custom(custom) => {
                let prompt = crate::builder::openai_chat(
                    model,
                    OpenAiChatOptions {
                        system,
                        messages: strings_from_py(Some(messages))?,
                        response_format,
                        output,
                        settings: resolve_openai_chat_settings(model_settings)?,
                        ..OpenAiChatOptions::default()
                    },
                )?;
                let mut native = prompt.into_native();
                native.provider = Some(skald_spec::ProviderName::Custom(custom));
                Prompt::from_native(native)
            }
        };
        if append_messages {
            prompt = append_py_messages(prompt, messages)?;
        }
        prompt.py_output_cls = py_output_cls;
        named_prompt(prompt, named)
    }

    /// Build an `OpenAI` Chat prompt from native constructor arguments.
    ///
    /// # Errors
    ///
    /// Raises `WyrdError` when an argument cannot be converted or the
    /// builder refuses the model, output schema, or request.
    #[staticmethod]
    #[pyo3(signature = (model, *, system=None, messages=None, response_format=None, output=None, cache=None, model_settings=None))]
    #[allow(
        clippy::too_many_arguments,
        reason = "pyo3 #[new]/#[staticmethod] signature must match the Python API surface; params correspond 1:1 to the exposed Python constructor keyword arguments"
    )]
    pub fn openai_chat(
        model: String,
        system: Option<String>,
        messages: Option<&Bound<'_, PyAny>>,
        response_format: Option<&Bound<'_, PyAny>>,
        output: Option<&Bound<'_, PyAny>>,
        cache: Option<&Bound<'_, PyAny>>,
        model_settings: Option<&Bound<'_, PyAny>>,
    ) -> WyrdPyResult<Self> {
        let (response_format, named) = response_format_from_py(response_format)?;
        let (output, py_output_cls) = output_from_py(output)?;
        let mut prompt = crate::builder::openai_chat(
            model,
            OpenAiChatOptions {
                system,
                messages: strings_from_py(messages)?,
                response_format,
                output,
                prompt_cache_key: cache_prompt_key(cache)?,
                settings: resolve_openai_chat_settings(model_settings)?,
            },
        )?;
        prompt.py_output_cls = py_output_cls;
        named_prompt(prompt, named)
    }

    /// Build an `OpenAI` Responses prompt from native constructor arguments.
    ///
    /// # Errors
    ///
    /// Raises `WyrdError` when an argument cannot be converted or the
    /// builder refuses the model, output schema, or request.
    #[staticmethod]
    #[pyo3(signature = (model, *, instructions=None, messages=None, response_format=None, output=None, model_settings=None))]
    #[allow(
        clippy::too_many_arguments,
        reason = "pyo3 #[new]/#[staticmethod] signature must match the Python API surface; params correspond 1:1 to the exposed Python constructor keyword arguments"
    )]
    pub fn openai_responses(
        model: String,
        instructions: Option<String>,
        messages: Option<&Bound<'_, PyAny>>,
        response_format: Option<&Bound<'_, PyAny>>,
        output: Option<&Bound<'_, PyAny>>,
        model_settings: Option<&Bound<'_, PyAny>>,
    ) -> WyrdPyResult<Self> {
        let (response_format, named) = response_format_from_py(response_format)?;
        let (output, py_output_cls) = output_from_py(output)?;
        let mut prompt = crate::builder::openai_responses(
            model,
            OpenAiResponsesOptions {
                instructions,
                messages: strings_from_py(messages)?,
                response_format,
                output,
                settings: resolve_openai_responses_settings(model_settings)?,
            },
        )?;
        prompt.py_output_cls = py_output_cls;
        named_prompt(prompt, named)
    }

    /// Build an Anthropic Messages prompt from native constructor arguments.
    ///
    /// # Errors
    ///
    /// Raises `WyrdError` when an argument cannot be converted or the
    /// builder refuses the model, output schema, or request.
    #[staticmethod]
    #[pyo3(signature = (model, *, system=None, messages=None, response_format=None, output=None, model_settings=None))]
    #[allow(
        clippy::too_many_arguments,
        reason = "pyo3 #[new]/#[staticmethod] signature must match the Python API surface; params correspond 1:1 to the exposed Python constructor keyword arguments"
    )]
    pub fn anthropic(
        model: String,
        system: Option<String>,
        messages: Option<&Bound<'_, PyAny>>,
        response_format: Option<&Bound<'_, PyAny>>,
        output: Option<&Bound<'_, PyAny>>,
        model_settings: Option<&Bound<'_, PyAny>>,
    ) -> WyrdPyResult<Self> {
        let (response_format, named) = response_format_from_py(response_format)?;
        let (output, py_output_cls) = output_from_py(output)?;
        let mut prompt = crate::builder::anthropic(
            model,
            AnthropicOptions {
                system,
                messages: strings_from_py(messages)?,
                response_format,
                output,
                settings: resolve_anthropic_settings(model_settings)?,
            },
        )?;
        prompt.py_output_cls = py_output_cls;
        named_prompt(prompt, named)
    }

    /// Build a Google Gemini `GenerateContent` prompt from native constructor arguments.
    ///
    /// # Errors
    ///
    /// Raises `WyrdError` when an argument cannot be converted or the
    /// builder refuses the model, output schema, or request.
    #[staticmethod]
    #[pyo3(signature = (model, *, system=None, messages=None, response_format=None, output=None, model_settings=None))]
    #[allow(
        clippy::too_many_arguments,
        reason = "pyo3 #[new]/#[staticmethod] signature must match the Python API surface; params correspond 1:1 to the exposed Python constructor keyword arguments"
    )]
    pub fn gemini(
        model: String,
        system: Option<String>,
        messages: Option<&Bound<'_, PyAny>>,
        response_format: Option<&Bound<'_, PyAny>>,
        output: Option<&Bound<'_, PyAny>>,
        model_settings: Option<&Bound<'_, PyAny>>,
    ) -> WyrdPyResult<Self> {
        let (response_format, named) = response_format_from_py(response_format)?;
        let (output, py_output_cls) = output_from_py(output)?;
        let options = GeminiOptions {
            system,
            messages: strings_from_py(messages)?,
            response_format,
            output,
            settings: resolve_google_settings(model_settings)?,
        };
        let mut prompt = crate::builder::gemini(model, options)?;
        prompt.py_output_cls = py_output_cls;
        named_prompt(prompt, named)
    }

    /// Build a Vertex `GenerateContent` prompt from native constructor arguments.
    ///
    /// # Errors
    ///
    /// Raises `WyrdError` when an argument cannot be converted or the
    /// builder refuses the model, output schema, or request.
    #[staticmethod]
    #[pyo3(signature = (model, *, system=None, messages=None, response_format=None, output=None, model_settings=None))]
    #[allow(
        clippy::too_many_arguments,
        reason = "pyo3 #[new]/#[staticmethod] signature must match the Python API surface; params correspond 1:1 to the exposed Python constructor keyword arguments"
    )]
    pub fn vertex(
        model: String,
        system: Option<String>,
        messages: Option<&Bound<'_, PyAny>>,
        response_format: Option<&Bound<'_, PyAny>>,
        output: Option<&Bound<'_, PyAny>>,
        model_settings: Option<&Bound<'_, PyAny>>,
    ) -> WyrdPyResult<Self> {
        let (response_format, named) = response_format_from_py(response_format)?;
        let (output, py_output_cls) = output_from_py(output)?;
        let options = GeminiOptions {
            system,
            messages: strings_from_py(messages)?,
            response_format,
            output,
            settings: resolve_google_settings(model_settings)?,
        };
        let mut prompt = crate::builder::vertex(model, options)?;
        prompt.py_output_cls = py_output_cls;
        named_prompt(prompt, named)
    }

    /// Return a copy with a system message applied.
    pub fn system(&self, text: String) -> WyrdPyResult<Self> {
        Ok(self.with_system(text)?)
    }

    /// Return a copy with a user message appended.
    pub fn user(&self, content: &Bound<'_, PyAny>) -> WyrdPyResult<Self> {
        append_py_content(self, "user", content)
    }

    /// Return a copy with an assistant message appended.
    pub fn assistant(&self, content: &Bound<'_, PyAny>) -> WyrdPyResult<Self> {
        append_py_content(self, "assistant", content)
    }

    /// Return a copy with a tool result appended.
    #[pyo3(signature = (tool_use_id, content, is_error=false))]
    pub fn tool_result(
        &self,
        tool_use_id: String,
        content: String,
        is_error: bool,
    ) -> WyrdPyResult<Self> {
        Ok(self.with_tool_result(tool_use_id, content, is_error)?)
    }

    /// Return an `OpenAI` Chat image URL content part as a native JSON shape.
    #[staticmethod]
    #[pyo3(signature = (url, detail=None))]
    pub fn openai_image_url(
        py: Python<'_>,
        url: String,
        detail: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        py_value(py, &crate::messages::openai_image_url_part(url, detail))
    }

    /// Return an `OpenAI` Chat audio content part as a native JSON shape.
    #[staticmethod]
    pub fn openai_audio(py: Python<'_>, data: String, format: String) -> WyrdPyResult<Py<PyAny>> {
        py_value(py, &crate::messages::openai_audio_part(data, format))
    }

    /// Return an `OpenAI` Chat file-id content part as a native JSON shape.
    #[staticmethod]
    pub fn openai_file_id(py: Python<'_>, file_id: String) -> WyrdPyResult<Py<PyAny>> {
        py_value(py, &crate::messages::openai_file_id_part(file_id))
    }

    /// Return an `OpenAI` Chat inline file content part as a native JSON shape.
    #[staticmethod]
    #[pyo3(signature = (file_data, filename=None))]
    pub fn openai_file_data(
        py: Python<'_>,
        file_data: String,
        filename: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        py_value(
            py,
            &crate::messages::openai_file_data_part(file_data, filename),
        )
    }

    /// Return an Anthropic image URL content block as a native JSON shape.
    #[staticmethod]
    pub fn anthropic_image_url(py: Python<'_>, url: String) -> WyrdPyResult<Py<PyAny>> {
        py_value(py, &crate::messages::anthropic_image_url_block(url))
    }

    /// Return an Anthropic base64 image content block as a native JSON shape.
    #[staticmethod]
    pub fn anthropic_image_base64(
        py: Python<'_>,
        media_type: String,
        data: String,
    ) -> WyrdPyResult<Py<PyAny>> {
        py_value(
            py,
            &crate::messages::anthropic_image_base64_block(media_type, data),
        )
    }

    /// Return an Anthropic image file-id content block as a native JSON shape.
    #[staticmethod]
    pub fn anthropic_image_file_id(py: Python<'_>, file_id: String) -> WyrdPyResult<Py<PyAny>> {
        py_value(py, &crate::messages::anthropic_image_file_id_block(file_id))
    }

    /// Return an Anthropic text document content block as a native JSON shape.
    #[staticmethod]
    #[pyo3(signature = (media_type, data, title=None))]
    pub fn anthropic_document_text(
        py: Python<'_>,
        media_type: String,
        data: String,
        title: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        py_value(
            py,
            &crate::messages::anthropic_document_text_block(media_type, data, title),
        )
    }

    /// Return an Anthropic document file-id content block as a native JSON shape.
    #[staticmethod]
    #[pyo3(signature = (file_id, title=None))]
    pub fn anthropic_document_file_id(
        py: Python<'_>,
        file_id: String,
        title: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        py_value(
            py,
            &crate::messages::anthropic_document_file_id_block(file_id, title),
        )
    }

    /// Return a Google inline-data part as a native JSON shape.
    #[staticmethod]
    pub fn google_inline_data(
        py: Python<'_>,
        mime_type: String,
        data: String,
    ) -> WyrdPyResult<Py<PyAny>> {
        py_value(
            py,
            &crate::messages::google_inline_data_part(mime_type, data),
        )
    }

    /// Return a Google file-data part as a native JSON shape.
    #[staticmethod]
    pub fn google_file_data(
        py: Python<'_>,
        mime_type: String,
        file_uri: String,
    ) -> WyrdPyResult<Py<PyAny>> {
        py_value(
            py,
            &crate::messages::google_file_data_part(mime_type, file_uri),
        )
    }

    /// Return a provider-native image URL part for the current prompt provider.
    ///
    /// # Errors
    ///
    /// Raises `WyrdError` for an invalid provider name or a provider with no
    /// image URL part, and when the part cannot be converted to Python.
    #[staticmethod]
    #[pyo3(signature = (url, *, detail=None, provider="openai"))]
    pub fn image_url(
        py: Python<'_>,
        url: String,
        detail: Option<String>,
        provider: &str,
    ) -> WyrdPyResult<Py<PyAny>> {
        match provider
            .parse()
            .map_err(|_| PromptBuilderError::InvalidProvider(provider.to_owned()))?
        {
            skald_spec::ProviderName::OpenAi => {
                py_value(py, &crate::messages::openai_image_url_part(url, detail))
            }
            skald_spec::ProviderName::Anthropic => {
                py_value(py, &crate::messages::anthropic_image_url_block(url))
            }
            other => Err(PromptBuilderError::UnsupportedRole {
                provider: other.to_string(),
                role: "image_url".to_owned(),
            }
            .into()),
        }
    }

    /// Return an Anthropic image base64 block as a native JSON shape.
    #[staticmethod]
    pub fn image_base64(
        py: Python<'_>,
        media_type: String,
        data: String,
    ) -> WyrdPyResult<Py<PyAny>> {
        py_value(
            py,
            &crate::messages::anthropic_image_base64_block(media_type, data),
        )
    }

    /// Return a Google file URI part as a native JSON shape.
    #[staticmethod]
    pub fn file_uri(
        py: Python<'_>,
        mime_type: String,
        file_uri: String,
    ) -> WyrdPyResult<Py<PyAny>> {
        py_value(
            py,
            &crate::messages::google_file_data_part(mime_type, file_uri),
        )
    }

    /// Return an `OpenAI` file-id content part as a native JSON shape.
    #[staticmethod]
    pub fn file_id(py: Python<'_>, file_id: String) -> WyrdPyResult<Py<PyAny>> {
        py_value(py, &crate::messages::openai_file_id_part(file_id))
    }

    /// Return an Anthropic text document block as a native JSON shape.
    #[staticmethod]
    #[pyo3(signature = (media_type, data, title=None))]
    pub fn document_text(
        py: Python<'_>,
        media_type: String,
        data: String,
        title: Option<String>,
    ) -> WyrdPyResult<Py<PyAny>> {
        py_value(
            py,
            &crate::messages::anthropic_document_text_block(media_type, data, title),
        )
    }

    /// Render declared variables and return an opaque provider request.
    #[pyo3(signature = (**kwargs))]
    pub fn render(&self, kwargs: Option<&Bound<'_, PyDict>>) -> WyrdPyResult<PyProviderRequest> {
        let owned = binding_pairs(None, None, kwargs)?;
        let borrowed = borrowed_pairs(&owned);
        Ok(PyProviderRequest::from_native(
            self.render_native(&borrowed)?,
        ))
    }

    /// Return a copy with one or more prompt variables bound.
    #[pyo3(signature = (name=None, value=None, **kwargs))]
    pub fn bind(
        &self,
        name: Option<&str>,
        value: Option<&Bound<'_, PyAny>>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> WyrdPyResult<Self> {
        let owned = binding_pairs(name, value, kwargs)?;
        require_binding_args(&owned)?;
        let borrowed = borrowed_pairs(&owned);
        Ok(Self::from_native(
            self.inner
                .bind(&borrowed)
                .map_err(PromptBuilderError::from)?,
        ))
    }

    /// Bind one or more prompt variables in place.
    #[pyo3(signature = (name=None, value=None, **kwargs))]
    pub fn bind_mut(
        &mut self,
        name: Option<&str>,
        value: Option<&Bound<'_, PyAny>>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> WyrdPyResult<()> {
        let owned = binding_pairs(name, value, kwargs)?;
        require_binding_args(&owned)?;
        let borrowed = borrowed_pairs(&owned);
        Ok(self
            .inner
            .bind_mut(&borrowed)
            .map_err(PromptBuilderError::from)?)
    }

    /// Return a copy with a media placeholder bound to a provider-native value.
    pub fn bind_media(&self, name: &str, media: PyRef<'_, PyMediaRef>) -> WyrdPyResult<Self> {
        Ok(Self::from_native(
            self.inner
                .bind_media(name, media.native())
                .map_err(PromptBuilderError::from)?,
        ))
    }

    /// Bind a media placeholder in place.
    pub fn bind_media_mut(&mut self, name: &str, media: PyRef<'_, PyMediaRef>) -> WyrdPyResult<()> {
        Ok(self
            .inner
            .bind_media_mut(name, media.native())
            .map_err(PromptBuilderError::from)?)
    }

    /// Return the provider name native dispatch sends this prompt to.
    #[getter]
    pub fn provider(&self) -> String {
        self.inner.provider().to_string()
    }

    /// Return the native provider request wrapper.
    #[getter]
    pub fn request(&self) -> PyProviderRequest {
        PyProviderRequest::from_native(self.inner.request.clone())
    }

    /// Return typed provider generation settings, or `None` for raw prompts.
    #[getter]
    pub fn model_settings(&self, py: Python<'_>) -> WyrdPyResult<Option<Py<PyAny>>> {
        Ok(match self.inner.settings_ref() {
            Some(skald_spec::ProviderSettingsRef::OpenAiChat(settings)) => {
                Some(PyOpenAiChatSettings::from_native(settings.clone()).into_py_any(py)?)
            }
            Some(skald_spec::ProviderSettingsRef::OpenAiResponses(settings)) => {
                Some(PyOpenAiResponsesSettings::from_native(settings.clone()).into_py_any(py)?)
            }
            Some(skald_spec::ProviderSettingsRef::Anthropic(settings)) => {
                Some(PyAnthropicSettings::from_native(settings.clone()).into_py_any(py)?)
            }
            Some(skald_spec::ProviderSettingsRef::Google(settings)) => {
                Some(PyGoogleGenerateSettings::from_native(settings.clone()).into_py_any(py)?)
            }
            None => None,
        })
    }

    /// Return native request messages or content turns as Python objects.
    #[getter]
    pub fn messages(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        wyrd_utils::py::json_to_pyobject(py, &request_messages_value(&self.inner.request))
            .map_err(Into::into)
    }

    /// Return the last native request message or content turn.
    #[getter]
    pub fn message(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        let messages = request_messages_value(&self.inner.request);
        let value = messages
            .as_array()
            .and_then(|values| values.last())
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        wyrd_utils::py::json_to_pyobject(py, &value).map_err(Into::into)
    }

    /// Return native system instructions when the provider has that field.
    #[getter]
    pub fn system_messages(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        wyrd_utils::py::json_to_pyobject(py, &request_system_value(&self.inner.request))
            .map_err(Into::into)
    }

    /// Replace the native provider request from a wrapper or JSON-like object.
    ///
    /// # Errors
    ///
    /// Raises `WyrdError` when the value is not a provider request or the
    /// shared construction boundary refuses its model or output schema.
    #[setter]
    pub fn set_request(&mut self, value: &Bound<'_, PyAny>) -> WyrdPyResult<()> {
        let request = provider_request_from_py(value)?;
        let model = request_model(&request).map_or_else(|| self.inner.model.clone(), str::to_owned);
        self.inner = crate::builder::finalize_prompt(request, model, self.inner.provider.take())?
            .into_native();
        Ok(())
    }

    /// Return the native model string.
    #[getter]
    pub fn model(&self) -> &str {
        &self.inner.model
    }

    /// Set the prompt model string and any native request model field.
    #[setter]
    pub fn set_model(&mut self, model: String) -> WyrdPyResult<()> {
        crate::coerce::checked_model(model.as_str())?;
        self.inner.model.clone_from(&model);
        set_request_model(&mut self.inner.request, model);
        Ok(())
    }

    /// Return declared render variables.
    #[getter]
    pub fn variables(&self) -> Vec<String> {
        self.inner.variables.clone()
    }

    /// Return declared media variables.
    #[getter]
    pub fn media_variables(&self) -> Vec<String> {
        self.inner.media_variables.clone()
    }

    /// Return the declared structured-output JSON Schema, or `None` for text.
    ///
    /// The schema is read from the prompt's provider-neutral response type,
    /// so it is the same object for every provider request shape.
    ///
    /// # Errors
    /// Returns a Wyrd error when the schema cannot be converted to Python.
    #[getter]
    pub fn response_schema(&self, py: Python<'_>) -> WyrdPyResult<Option<Py<PyAny>>> {
        match &self.inner.response_type {
            skald_spec::ResponseType::Text => Ok(None),
            skald_spec::ResponseType::JsonSchema { schema, .. } => py_value(py, schema).map(Some),
        }
    }

    /// Return the declared structured-output schema name, or `None` for text.
    #[getter]
    pub fn response_schema_name(&self) -> Option<&str> {
        match &self.inner.response_type {
            skald_spec::ResponseType::Text => None,
            skald_spec::ResponseType::JsonSchema { name, .. } => Some(name),
        }
    }

    /// Return the authored prompt JSON as a Python dictionary.
    ///
    /// # Errors
    /// Raises `WyrdError` when the authored form does not serialize or convert
    /// to a Python value.
    pub fn model_dump(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        py_value(py, &self.inner)
    }

    /// Return this prompt as a JSON string.
    ///
    /// # Errors
    /// Raises `WyrdError` when the authored form does not serialize.
    pub fn model_dump_json(&self) -> WyrdPyResult<String> {
        Ok(serde_json::to_string(&self.inner)?)
    }

    /// Build a prompt from serialized authored prompt JSON.
    ///
    /// # Errors
    /// Raises `WyrdError` when `data` is not JSON or does not compile as an
    /// authored Prompt.
    #[staticmethod]
    pub fn model_validate_json(data: &str) -> WyrdPyResult<Self> {
        Ok(Self::from_native(
            serde_json::from_str(data).map_err(invalid_authored_json)?,
        ))
    }

    /// Load a bare prompt spec from JSON or YAML.
    #[staticmethod]
    pub fn load(path: std::path::PathBuf) -> WyrdPyResult<Self> {
        Ok(crate::loader::load_prompt(path)?)
    }

    /// Dump a bare prompt spec to JSON or YAML.
    pub fn dump(&self, path: std::path::PathBuf) -> WyrdPyResult<()> {
        Ok(crate::loader::dump_prompt(self, path)?)
    }

    /// Return a concise Python representation.
    pub fn __repr__(&self) -> String {
        format!(
            "Prompt(provider={:?}, model={:?})",
            self.provider(),
            self.inner.model
        )
    }

    /// Return a pretty JSON string for interactive inspection.
    pub fn __str__(&self) -> String {
        wyrd_utils::json::pretty_json_string(&self.inner)
    }
}

#[cfg(feature = "python")]
#[pyo3::pymethods]
impl PyProviderRequest {
    /// Return the native provider request as a Python dictionary.
    /// Escape hatch for `RawV1` and any provider variant without a typed projection.
    pub fn model_dump(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        py_value(py, self.inner.as_ref())
    }

    /// Return the native provider request as a JSON string.
    /// Escape hatch for `RawV1` and any provider variant without a typed projection.
    pub fn model_dump_json(&self) -> WyrdPyResult<String> {
        Ok(serde_json::to_string(self.inner.as_ref())?)
    }

    /// Return the request dialect's default provider, such as "google" for a Vertex body.
    /// `Prompt.provider` names the dispatch destination.
    #[getter]
    pub fn provider(&self) -> String {
        self.inner.provider().to_string()
    }

    /// Return a typed `OpenAI` Chat Completions request accessor.
    /// Raises `WyrdError` when the provider is not openai chat.
    pub fn openai(&self) -> WyrdPyResult<python::PyOpenAiChatRequest> {
        match self.inner.as_ref() {
            skald_spec::ProviderRequest::OpenAiChatCompletion(_) => {
                Ok(python::PyOpenAiChatRequest::new(Arc::clone(&self.inner)))
            }
            other => Err(wrong_provider("openai", other.provider()).into()),
        }
    }

    /// Return a typed `OpenAI` Responses API request accessor.
    /// Raises `WyrdError` when the provider is not openai responses.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongProvider`] for another request format.
    pub fn openai_responses(&self) -> WyrdPyResult<python::PyOpenAiResponsesRequest> {
        match self.inner.as_ref() {
            skald_spec::ProviderRequest::OpenAiResponses(_) => Ok(
                python::PyOpenAiResponsesRequest::new(Arc::clone(&self.inner)),
            ),
            other => Err(wrong_provider("openai_responses", other.provider()).into()),
        }
    }

    /// Return a typed Anthropic Messages request accessor.
    /// Raises `WyrdError` when the provider is not anthropic.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongProvider`] for another request format.
    pub fn anthropic(&self) -> WyrdPyResult<python::PyAnthropicMessagesRequest> {
        match self.inner.as_ref() {
            skald_spec::ProviderRequest::AnthropicMessage(_) => Ok(
                python::PyAnthropicMessagesRequest::new(Arc::clone(&self.inner)),
            ),
            other => Err(wrong_provider("anthropic", other.provider()).into()),
        }
    }

    /// Return a typed Google Gemini request accessor.
    /// Raises `WyrdError` when the provider is not google/gemini.
    ///
    /// # Errors
    ///
    /// Returns [`PromptBuilderError::WrongProvider`] for another request format.
    pub fn gemini(&self) -> WyrdPyResult<python::PyGeminiRequest> {
        match self.inner.as_ref() {
            skald_spec::ProviderRequest::GeminiGenerateContent(_) => {
                Ok(python::PyGeminiRequest::new(Arc::clone(&self.inner)))
            }
            other => Err(wrong_provider("gemini", other.provider()).into()),
        }
    }

    /// Return native request messages or content turns as Python objects.
    #[getter]
    pub fn messages(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        wyrd_utils::py::json_to_pyobject(py, &request_messages_value(self.inner.as_ref()))
            .map_err(Into::into)
    }

    /// Return the last native request message or content turn.
    #[getter]
    pub fn message(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        let messages = request_messages_value(self.inner.as_ref());
        let value = messages
            .as_array()
            .and_then(|values| values.last())
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        wyrd_utils::py::json_to_pyobject(py, &value).map_err(Into::into)
    }

    /// Return native system instructions when the provider has that field.
    #[getter]
    pub fn system(&self, py: Python<'_>) -> WyrdPyResult<Py<PyAny>> {
        wyrd_utils::py::json_to_pyobject(py, &request_system_value(self.inner.as_ref()))
            .map_err(Into::into)
    }

    /// Return a concise Python representation.
    pub fn __repr__(&self) -> String {
        format!("ProviderRequest(provider={:?})", self.provider())
    }

    /// Return a pretty JSON string for interactive inspection.
    pub fn __str__(&self) -> String {
        wyrd_utils::json::pretty_json_string(self.inner.as_ref())
    }
}

#[cfg(feature = "python")]
fn append_py_messages(mut prompt: Prompt, messages: &Bound<'_, PyAny>) -> WyrdPyResult<Prompt> {
    if messages.is_instance_of::<PyString>() {
        return Ok(prompt.with_user(messages.extract::<String>()?)?);
    }
    if let Ok(list) = messages.cast::<PyList>() {
        for item in list.iter() {
            prompt = append_py_content(&prompt, "user", &item)?;
        }
        return Ok(prompt);
    }
    if let Ok(tuple) = messages.cast::<PyTuple>() {
        for item in tuple.iter() {
            prompt = append_py_content(&prompt, "user", &item)?;
        }
        return Ok(prompt);
    }
    append_py_content(&prompt, "user", messages)
}

#[cfg(feature = "python")]
fn binding_pairs(
    name: Option<&str>,
    value: Option<&Bound<'_, PyAny>>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> WyrdPyResult<Vec<(String, String)>> {
    let mut owned = Vec::new();
    if let (Some(name), Some(value)) = (name, value) {
        owned.push((name.to_owned(), value.str()?.extract::<String>()?));
    }
    if let Some(kwargs) = kwargs {
        for (key, value) in kwargs.iter() {
            owned.push((key.extract::<String>()?, value.str()?.extract::<String>()?));
        }
    }
    Ok(owned)
}

#[cfg(feature = "python")]
fn borrowed_pairs(owned: &[(String, String)]) -> Vec<(&str, &str)> {
    owned
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect()
}

#[cfg(feature = "python")]
fn require_binding_args(owned: &[(String, String)]) -> WyrdPyResult<()> {
    if owned.is_empty() {
        return Err(PromptBuilderError::Validation(
            "must provide either (name, value) or keyword arguments for binding".to_owned(),
        )
        .into());
    }
    Ok(())
}

/// Convert a Python `set_request` argument into a native [`ProviderRequest`].
///
/// A native `ProviderRequest` object is cloned as is; any other value is
/// converted to JSON and decoded as a provider-shaped request body, so
/// authored dicts reach the same typed wire shape.
///
/// # Errors
/// Returns the boundary conversion error when the value cannot be converted
/// to JSON, and [`PromptBuilderError::Validation`] (the public
/// `WYRD_PROMPT_400_INVALID`) when the JSON is not a provider request.
#[cfg(feature = "python")]
fn provider_request_from_py(value: &Bound<'_, PyAny>) -> WyrdPyResult<ProviderRequest> {
    if let Ok(request) = value.extract::<PyRef<'_, PyProviderRequest>>() {
        return Ok((*request.inner).clone());
    }
    Ok(
        serde_json::from_value(wyrd_utils::py::pyobject_to_json(value)?)
            .map_err(invalid_authored_json)?,
    )
}

#[cfg(feature = "python")]
fn request_model(request: &ProviderRequest) -> Option<&str> {
    match request {
        ProviderRequest::OpenAiChatCompletion(request) => Some(&request.model),
        ProviderRequest::OpenAiResponses(request) => Some(&request.model),
        ProviderRequest::OpenAiEmbeddings(request) => Some(&request.model),
        ProviderRequest::AnthropicMessage(request) => Some(&request.model),
        ProviderRequest::GoogleBatchEmbed(request) => request
            .requests
            .first()
            .map(|request| request.model.as_str()),
        _ => None,
    }
}

#[cfg(feature = "python")]
fn set_request_model(request: &mut ProviderRequest, model: String) {
    match request {
        ProviderRequest::OpenAiChatCompletion(request) => request.model = model,
        ProviderRequest::OpenAiResponses(request) => request.model = model,
        ProviderRequest::OpenAiEmbeddings(request) => request.model = model,
        ProviderRequest::AnthropicMessage(request) => request.model = model,
        ProviderRequest::GoogleBatchEmbed(request) => {
            for request in &mut request.requests {
                request.model.clone_from(&model);
            }
        }
        _ => {}
    }
}

#[cfg(feature = "python")]
fn request_messages_value(request: &ProviderRequest) -> serde_json::Value {
    match request {
        ProviderRequest::OpenAiChatCompletion(request) => serde_json::to_value(&request.messages),
        ProviderRequest::OpenAiResponses(request) => serde_json::to_value(request.input.items()),
        ProviderRequest::AnthropicMessage(request) => serde_json::to_value(&request.messages),
        ProviderRequest::GeminiGenerateContent(request) => serde_json::to_value(&request.contents),
        _ => Ok(serde_json::Value::Array(Vec::new())),
    }
    .unwrap_or(serde_json::Value::Null)
}

#[cfg(feature = "python")]
fn request_system_value(request: &ProviderRequest) -> serde_json::Value {
    match request {
        ProviderRequest::OpenAiChatCompletion(request) => serde_json::to_value(
            request
                .messages
                .iter()
                .filter(|message| message.role == "system")
                .collect::<Vec<_>>(),
        ),
        ProviderRequest::OpenAiResponses(request) => serde_json::to_value(&request.instructions),
        ProviderRequest::AnthropicMessage(request) => serde_json::to_value(&request.system),
        ProviderRequest::GeminiGenerateContent(request) => {
            serde_json::to_value(&request.system_instruction)
        }
        _ => Ok(serde_json::Value::Null),
    }
    .unwrap_or(serde_json::Value::Null)
}

/// A builder `response_format` and, for a named format such as `"verdict"`
/// or `{"kind": "verdict", "data": Model}`, that name, which
/// [`named_prompt`] applies after the builder ran.
#[cfg(feature = "python")]
type FormatFromPy = (Option<ResponseFormat>, Option<NamedResponseFormat>);

/// Reads a Python `response_format`: a `ResponseFormat`, a JSON Schema or
/// Pydantic model, a format name, or `{"kind": name, "data": schema}` whose
/// `data` may itself be a Pydantic model.
///
/// # Errors
///
/// Raises `WyrdError` for a value that is none of these.
#[cfg(feature = "python")]
fn response_format_from_py(value: Option<&Bound<'_, PyAny>>) -> WyrdPyResult<FormatFromPy> {
    let Some(value) = value.filter(|value| !value.is_none()) else {
        return Ok((None, None));
    };

    if let Ok(format) = value.extract::<PyRef<'_, ResponseFormat>>() {
        return Ok((Some(format.clone()), None));
    }
    if let Ok(name) = value.extract::<String>() {
        return Ok((None, Some(NamedResponseFormat::Name(name))));
    }
    if let Ok(named) = value.cast::<PyDict>()
        && named.contains("kind")?
    {
        let mut expanded = serde_json::Map::new();
        for (key, item) in named.iter() {
            let key = key.extract::<String>()?;
            let item = if key == "data" && !item.is_none() {
                output_schema_from_py(&item)?
            } else {
                wyrd_utils::py::pyobject_to_json(&item)?
            };
            expanded.insert(key, item);
        }
        let named = serde_json::from_value(expanded.into())
            .map_err(|error| PromptBuilderError::Validation(error.to_string()))?;
        return Ok((None, Some(named)));
    }

    let schema = crate::coerce::schema_from_py(value)?;
    Ok((Some(ResponseFormat::json_schema("response", schema)?), None))
}

/// The JSON Schema a Python output description stands for: a JSON Schema
/// as is, or a Pydantic model class's schema normalized for structured
/// output.
///
/// # Errors
///
/// Raises `WyrdError` for a value that is neither.
#[cfg(feature = "python")]
pub fn output_schema_from_py(value: &Bound<'_, PyAny>) -> WyrdPyResult<serde_json::Value> {
    let mut schema = crate::coerce::schema_from_py(value)?;
    if is_pydantic_model(value.py(), value) {
        normalize_output_schema(&mut schema);
    }
    Ok(schema)
}

/// Applies a named `response_format` to a built `prompt`: the authored form
/// carries the name, and Wyrd resolves its schema into the native request.
///
/// # Errors
///
/// Raises `WyrdError` for an unknown name, an invalid `data` schema, or a
/// request that already sets its own response format, such as from `output`.
#[cfg(feature = "python")]
fn named_prompt(prompt: Prompt, named: Option<NamedResponseFormat>) -> WyrdPyResult<Prompt> {
    let Some(named) = named else {
        return Ok(prompt);
    };
    Ok(prompt.with_named_response_format(named)?)
}

/// `(response_format, retained_pydantic_class)` produced by `output_from_py`.
///
/// The class is `Some` only when the caller passed a Pydantic `BaseModel`
/// subclass and we need to retain it for structured-output instantiation.
#[cfg(feature = "python")]
type OutputFromPy = (Option<ResponseFormat>, Option<Arc<pyo3::Py<pyo3::PyAny>>>);

#[cfg(feature = "python")]
fn output_from_py(value: Option<&Bound<'_, PyAny>>) -> WyrdPyResult<OutputFromPy> {
    let Some(value) = value.filter(|v| !v.is_none()) else {
        return Ok((None, None));
    };

    // Already a ResponseFormat pyclass — pass through, no class to retain.
    if let Ok(format) = value.extract::<PyRef<'_, ResponseFormat>>() {
        return Ok((Some(format.clone()), None));
    }

    let py = value.py();

    // Pydantic BaseModel subclass — call model_json_schema() and retain the class.
    if is_pydantic_model(py, value) {
        let mut schema = crate::coerce::schema_from_py(value)
            .map_err(|e| PromptBuilderError::Validation(e.to_string()))?;
        normalize_output_schema(&mut schema);
        let name = value
            .getattr("__name__")
            .and_then(|n| n.extract::<String>())
            .unwrap_or_else(|_| "structured_output".to_owned());
        let fmt = ResponseFormat::json_schema(name, schema)?;
        return Ok((Some(fmt), Some(Arc::new(value.clone().unbind()))));
    }

    // dict input — raw JSON Schema or dict[str, type].
    if let Ok(dict) = value.cast::<PyDict>() {
        let mut schema = if is_raw_json_schema(dict) {
            crate::coerce::schema_from_py(value)
                .map_err(|e| PromptBuilderError::Validation(e.to_string()))?
        } else {
            annotation_dict_to_schema(py, dict)?
        };
        normalize_output_schema(&mut schema);
        return Ok((
            Some(ResponseFormat::json_schema("structured_output", schema)?),
            None,
        ));
    }

    Err(PromptBuilderError::Validation(
        "output must be a dict[str, type], pydantic.BaseModel subclass, or ResponseFormat".into(),
    )
    .into())
}

#[cfg(feature = "python")]
fn is_pydantic_model<'py>(py: pyo3::Python<'py>, obj: &Bound<'py, PyAny>) -> bool {
    let Ok(pydantic) = py.import("pydantic") else {
        return false;
    };
    let Ok(basemodel) = pydantic.getattr("BaseModel") else {
        return false;
    };
    let Ok(builtins) = py.import("builtins") else {
        return false;
    };
    let Ok(is_subclass) = builtins.getattr("issubclass") else {
        return false;
    };
    is_subclass
        .call1((obj, basemodel))
        .and_then(|r| r.extract::<bool>())
        .unwrap_or(false)
}

#[cfg(feature = "python")]
fn is_raw_json_schema(dict: &Bound<'_, pyo3::types::PyDict>) -> bool {
    dict.get_item("type").ok().flatten().is_some()
        || dict.get_item("properties").ok().flatten().is_some()
        || dict.get_item("$schema").ok().flatten().is_some()
}

#[cfg(any(test, feature = "python"))]
fn normalize_output_schema(schema: &mut serde_json::Value) {
    if let Some(obj) = schema.as_object_mut() {
        obj.entry("additionalProperties")
            .or_insert(serde_json::Value::Bool(false));
    }
}

#[cfg(feature = "python")]
fn annotation_dict_to_schema<'py>(
    py: pyo3::Python<'py>,
    dict: &Bound<'py, pyo3::types::PyDict>,
) -> WyrdPyResult<serde_json::Value> {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    for (k, v) in dict.iter() {
        let key = k.extract::<String>().map_err(|_| {
            PromptBuilderError::Validation("output schema keys must be strings".into())
        })?;
        let schema = py_annotation_to_schema(py, &v)?;
        properties.insert(key.clone(), schema);
        required.push(serde_json::Value::String(key));
    }
    Ok(serde_json::json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    }))
}

#[cfg(feature = "python")]
fn py_annotation_to_schema<'py>(
    py: pyo3::Python<'py>,
    ann: &Bound<'py, PyAny>,
) -> WyrdPyResult<serde_json::Value> {
    let builtins = py
        .import("builtins")
        .map_err(|e| PromptBuilderError::Validation(e.to_string()))?;

    let primitives: &[(&str, &str)] = &[
        ("str", "string"),
        ("int", "integer"),
        ("float", "number"),
        ("bool", "boolean"),
    ];
    for (builtin_name, json_type) in primitives {
        if let Ok(bt) = builtins.getattr(*builtin_name)
            && ann.is(&bt)
        {
            return Ok(serde_json::json!({"type": json_type}));
        }
    }

    // Python 3.10+ `T | None` — types.UnionType has __args__ but no __origin__.
    // Must be checked before the __origin__ branch so `str | None` is handled correctly.
    if ann.getattr("__origin__").is_err()
        && let Ok(args) = ann.getattr("__args__")
        && args.try_iter().is_ok()
    {
        let none_type = py.None().bind(py).get_type().into_any();
        if let Ok(iter) = args.try_iter() {
            let non_none: Vec<_> = iter.flatten().filter(|a| !a.is(&none_type)).collect();
            if !non_none.is_empty() {
                return py_annotation_to_schema(py, &non_none[0]);
            }
        }
    }

    // Generic aliases — inspect __origin__ and __args__.
    if let Ok(origin) = ann.getattr("__origin__") {
        // list[T]
        if let Ok(list_t) = builtins.getattr("list")
            && origin.is(&list_t)
        {
            let items = if let Ok(args) = ann.getattr("__args__") {
                if let Ok(item) = args.get_item(0) {
                    py_annotation_to_schema(py, &item)?
                } else {
                    serde_json::json!({})
                }
            } else {
                serde_json::json!({})
            };
            return Ok(serde_json::json!({"type": "array", "items": items}));
        }
        // dict[K, V]
        if let Ok(dict_t) = builtins.getattr("dict")
            && origin.is(&dict_t)
        {
            return Ok(serde_json::json!({"type": "object"}));
        }
        // Optional[T] / Union[T, None]
        if let Ok(args) = ann.getattr("__args__") {
            let none_type = py.None().bind(py).get_type().into_any();
            if let Ok(iter) = args.try_iter() {
                for arg in iter.flatten() {
                    if !arg.is(&none_type) {
                        return py_annotation_to_schema(py, &arg);
                    }
                }
            }
        }
    }

    // Nested Pydantic BaseModel — inline its schema recursively.
    if is_pydantic_model(py, ann) {
        let mut schema = crate::coerce::schema_from_py(ann)
            .map_err(|e| PromptBuilderError::Validation(e.to_string()))?;
        normalize_output_schema(&mut schema);
        return Ok(schema);
    }

    Err(PromptBuilderError::Validation(format!(
        "unsupported output annotation: {ann} — supported types are str, int, float, \
         bool, list[T], dict[K,V], Optional[T], and pydantic.BaseModel subclasses"
    ))
    .into())
}

#[cfg(feature = "python")]
fn cache_prompt_key(value: Option<&Bound<'_, PyAny>>) -> WyrdPyResult<Option<String>> {
    let Some(value) = value.filter(|value| !value.is_none()) else {
        return Ok(None);
    };
    if let Ok(text) = value.extract::<String>() {
        return Ok(Some(text));
    }
    if let Ok(dict) = value.cast::<PyDict>() {
        if let Ok(Some(item)) = dict.get_item("prompt_cache_key") {
            return Ok(Some(item.extract::<String>()?));
        }
        if let Ok(Some(item)) = dict.get_item("key") {
            return Ok(Some(item.extract::<String>()?));
        }
    }
    Ok(Some(value.str()?.extract::<String>()?))
}

/// Append one Python `content` turn for `role`: a string is a plain text
/// turn and anything else is the format's native content parts, both
/// through the shared Prompt operations.
///
/// # Errors
///
/// Returns the conversion error for content that is not JSON-compatible and
/// the errors of [`Prompt::with_user`], [`Prompt::with_assistant`], and
/// [`Prompt::with_content`].
#[cfg(feature = "python")]
fn append_py_content(
    prompt: &Prompt,
    role: &str,
    content: &Bound<'_, PyAny>,
) -> WyrdPyResult<Prompt> {
    if let Ok(text) = content.extract::<String>() {
        return match role {
            "assistant" => Ok(prompt.with_assistant(text)?),
            _ => Ok(prompt.with_user(text)?),
        };
    }

    let value = wyrd_utils::py::pyobject_to_json(content)?;
    Ok(prompt.with_content(role, value)?)
}

#[cfg(feature = "python")]
fn py_value<T>(py: Python<'_>, value: &T) -> WyrdPyResult<Py<PyAny>>
where
    T: serde::Serialize,
{
    Ok(wyrd_utils::py::json_to_pyobject(
        py,
        &serde_json::to_value(value)?,
    )?)
}

/// Proves the content editors' state transitions on every editable request
/// format: bound data stays data, newly authored placeholders become
/// required, system replacement drops only its own declarations, and compiled
/// media kinds and named formats survive an edit.
#[cfg(test)]
mod edit_tests {
    use serde_json::{Value, json};
    use skald_spec::{AuthoredPrompt, MediaRef, ProviderRequest, SkaldError};

    use super::Prompt;
    use crate::builder::{
        AnthropicOptions, GeminiOptions, OpenAiChatOptions, OpenAiResponsesOptions, anthropic,
        gemini, openai_chat, openai_responses,
    };
    use crate::error::PromptBuilderError;

    /// One builder per editable request format, given optional system text
    /// and user messages, paired with that format's rich text part.
    type Build = fn(Option<&str>, &[&str]) -> Prompt;
    /// A format's name, builder, and rich text part.
    type Format = (&'static str, Build, fn(&str) -> Value);

    /// Every editable format, built through its public builder.
    fn formats() -> [Format; 4] {
        /// Owned copies of `messages`.
        fn texts(messages: &[&str]) -> Vec<String> {
            messages.iter().map(|text| (*text).to_owned()).collect()
        }
        [
            (
                "openai_chat",
                |system, messages| {
                    openai_chat(
                        "gpt-test",
                        OpenAiChatOptions {
                            system: system.map(str::to_owned),
                            messages: texts(messages),
                            ..OpenAiChatOptions::default()
                        },
                    )
                    .expect("chat builds")
                },
                |text| json!({"type": "text", "text": text}),
            ),
            (
                "openai_responses",
                |system, messages| {
                    openai_responses(
                        "gpt-test",
                        OpenAiResponsesOptions {
                            instructions: system.map(str::to_owned),
                            messages: texts(messages),
                            ..OpenAiResponsesOptions::default()
                        },
                    )
                    .expect("responses builds")
                },
                |text| json!({"type": "input_text", "text": text}),
            ),
            (
                "anthropic",
                |system, messages| {
                    anthropic(
                        "claude-test",
                        AnthropicOptions {
                            system: system.map(str::to_owned),
                            messages: texts(messages),
                            ..AnthropicOptions::default()
                        },
                    )
                    .expect("anthropic builds")
                },
                |text| json!({"type": "text", "text": text}),
            ),
            (
                "gemini",
                |system, messages| {
                    gemini(
                        "gemini-test",
                        GeminiOptions {
                            system: system.map(str::to_owned),
                            messages: texts(messages),
                            ..GeminiOptions::default()
                        },
                    )
                    .expect("gemini builds")
                },
                |text| json!({"text": text}),
            ),
        ]
    }

    /// `prompt` with `vars` bound by the native Prompt.
    ///
    /// # Panics
    ///
    /// Panics when the bind fails.
    fn bind(prompt: &Prompt, vars: &[(&str, &str)]) -> Prompt {
        Prompt::from_native(prompt.native().bind(vars).expect("binds"))
    }

    /// The missing variable a refused render names.
    ///
    /// # Panics
    ///
    /// Panics when `result` is not a missing-variable refusal.
    fn missing(result: Result<ProviderRequest, crate::error::PromptBuilderError>) -> String {
        match result {
            Err(PromptBuilderError::Skald(SkaldError::MissingVariable(name))) => name,
            other => panic!("expected a missing variable, got {other:?}"),
        }
    }

    /// The JSON of `prompt` rendered with `vars`.
    ///
    /// # Panics
    ///
    /// Panics when the render fails.
    fn rendered(prompt: &Prompt, vars: &[(&str, &str)]) -> String {
        serde_json::to_string(&prompt.render_native(vars).expect("renders")).expect("json")
    }

    /// Proves every content editor keeps bound template-looking text and
    /// media spellings as data, while placeholders it newly authors become
    /// required, across repeated edits with binds before and after them.
    ///
    /// # Panics
    ///
    /// Panics when an edit, refusal, or rendered value differs.
    #[test]
    fn edits_keep_bound_data_literal_and_require_new_authored_variables() {
        let data = "literal {{other}} ${media:pic}";
        for (format, build, text_part) in formats() {
            let prompt = bind(&build(None, &["Hello {{value}}"]), &[("value", data)]);
            assert!(prompt.native().variables.is_empty(), "{format}");
            let edited = prompt
                .with_user("plain")
                .and_then(|prompt| prompt.with_assistant("said {{said}}"))
                .and_then(|prompt| prompt.with_content("user", text_part("rich {{rich}}")))
                .and_then(|prompt| prompt.with_content("assistant", json!([text_part("ok")])))
                .and_then(|prompt| prompt.with_tool_result("call_1", "tool {{tool}}", false))
                .and_then(|prompt| prompt.with_system("system {{sys}}"))
                .expect("edits apply");
            assert_eq!(
                edited.native().variables,
                ["said", "rich", "tool", "sys"],
                "{format}"
            );
            assert!(edited.native().media_variables.is_empty(), "{format}");
            assert_eq!(missing(edited.render_native(&[])), "said", "{format}");

            let edited = bind(&edited, &[("said", "{{again}}"), ("rich", "${media:late}")])
                .with_user("more")
                .expect("edits after binding");
            assert_eq!(edited.native().variables, ["tool", "sys"], "{format}");
            let text = rendered(&edited, &[("tool", "T"), ("sys", "S")]);
            for kept in [
                "literal {{other}} ${media:pic}",
                "said {{again}}",
                "rich ${media:late}",
            ] {
                assert!(text.contains(kept), "{format} keeps {kept}: {text}");
            }
            assert!(
                text.contains("tool T") && text.contains("system S"),
                "{format}"
            );
        }
    }

    /// Proves rich content keeps the media placeholders it authors after a
    /// binding: the new placeholder must be bound before render, and binds.
    ///
    /// # Panics
    ///
    /// Panics when the authored media is not required or does not bind.
    #[test]
    fn edits_require_newly_authored_media_after_binding() {
        let image = MediaRef::image_base64("image/png", "iVBORw0KGgo=");
        for (format, build, text_part) in formats() {
            let prompt = bind(
                &build(None, &["Hello {{value}}"]),
                &[("value", "${media:pic}")],
            )
            .with_content("user", text_part("see ${media:shot}"))
            .expect("rich content appends");
            assert_eq!(prompt.native().media_variables, ["shot"], "{format}");
            assert!(matches!(
                prompt.render_native(&[]),
                Err(PromptBuilderError::Skald(SkaldError::MissingMediaVariable { name })) if name == "shot"
            ));
            let bound = prompt.native().bind_media("shot", &image).expect("binds");
            let text = serde_json::to_string(&bound.render(&[]).expect("renders")).expect("json");
            assert!(
                text.contains("iVBORw0KGgo=") && text.contains("${media:pic}"),
                "{format}"
            );
        }
    }

    /// Proves system replacement drops requirements only the replaced text
    /// declared, keeps those still authored elsewhere, and, for `OpenAI`
    /// Chat, inserts another system message that keeps the earlier one.
    ///
    /// # Panics
    ///
    /// Panics when a replaced or retained requirement differs.
    #[test]
    fn system_replacement_replaces_only_its_own_declarations() {
        for (format, build, _) in formats() {
            let data_only = bind(&build(Some("{{x}}"), &["{{a}}"]), &[("a", "{{x}}")]);
            let authored_twice = build(Some("{{x}}"), &["{{x}}"]);
            let data_only = data_only.with_system("plain").expect("system replaces");
            let authored_twice = authored_twice
                .with_system("plain")
                .expect("system replaces");
            assert_eq!(missing(authored_twice.render_native(&[])), "x", "{format}");
            if format == "openai_chat" {
                let ProviderRequest::OpenAiChatCompletion(request) = &data_only.native().request
                else {
                    panic!("chat request");
                };
                assert_eq!(request.messages.len(), 3, "chat inserts a system message");
                assert_eq!(missing(data_only.render_native(&[])), "x");
            } else {
                assert!(data_only.native().variables.is_empty(), "{format}");
                let text = rendered(&data_only, &[]);
                assert!(text.contains("{{x}}") && text.contains("plain"), "{format}");
            }
        }
    }

    /// Proves an edit keeps the compiled state the request cannot carry: a
    /// portable image binding's kind and a named format's resolution, with
    /// its destination.
    ///
    /// # Panics
    ///
    /// Panics when an edit drops a media kind, a named-format refusal, the
    /// resolved schema, or the destination.
    #[test]
    fn edits_keep_compiled_media_kinds_and_named_formats() {
        let authored: AuthoredPrompt = serde_json::from_value(json!({
            "provider": "anthropic", "model": "claude-test",
            "settings": {"max_output_tokens": 8},
            "messages": [{"role": "user", "content": [{"type": "image", "source": "${media:photo}"}]}],
        }))
        .expect("authored decodes");
        let edited = Prompt::from_native(authored.compile().expect("compiles"))
            .with_content("user", json!({"type": "text", "text": "more"}))
            .expect("edits");
        let document = MediaRef::document_base64("application/pdf", "JVBERi0=");
        assert!(matches!(
            edited.native().bind_media("photo", &document),
            Err(SkaldError::InvalidMediaType(_))
        ));
        let image = MediaRef::image_base64("image/png", "iVBORw0KGgo=");
        let bound = edited
            .native()
            .bind_media("photo", &image)
            .expect("image binds");
        bound.render(&[]).expect("renders");

        let named: AuthoredPrompt = serde_json::from_value(json!({
            "provider": "google", "model": "gemini-test",
            "messages": [{"role": "user", "content": "{{claim}}"}],
            "response_format": "verdict",
        }))
        .expect("authored decodes");
        let unresolved = Prompt::from_native(named.compile().expect("compiles"))
            .with_user("more")
            .expect("edits");
        assert!(matches!(
            unresolved.render_native(&[("claim", "c")]),
            Err(PromptBuilderError::Skald(SkaldError::PromptInvalid { field, .. })) if field == "response_format"
        ));
        let schema = json!({"type": "object", "properties": {"outcome": {"type": "string"}}});
        let resolved = named
            .compile_with(|_| Ok(schema.as_object().expect("object").clone()))
            .expect("compiles");
        let response_type = resolved.response_type.clone();
        let resolved = Prompt::from_native(resolved)
            .with_user("more")
            .expect("edits");
        assert_eq!(resolved.native().response_type, response_type);
        assert_eq!(
            resolved.native().provider,
            Some(skald_spec::ProviderName::Google)
        );
        resolved
            .render_native(&[("claim", "c")])
            .expect("resolved renders");
    }
}

#[cfg(test)]
mod output_schema_tests {
    use super::normalize_output_schema;

    #[test]
    fn normalize_adds_additional_properties_when_absent() {
        let mut schema = serde_json::json!({"type": "object", "properties": {}});
        normalize_output_schema(&mut schema);
        assert_eq!(schema["additionalProperties"], false);
    }

    #[test]
    fn normalize_does_not_overwrite_existing_additional_properties() {
        let mut schema =
            serde_json::json!({"type": "object", "additionalProperties": {"type": "string"}});
        normalize_output_schema(&mut schema);
        assert_eq!(
            schema["additionalProperties"],
            serde_json::json!({"type": "string"})
        );
    }
}
