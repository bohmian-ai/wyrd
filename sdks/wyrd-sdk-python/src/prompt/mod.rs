//! `wyrd.prompt` registration: the shared Skald Prompt classes, the `OpenAI`
//! Responses views in [`openai_responses`], plus the
//! Verdict and code review factories this SDK adds to their `ResponseFormat`
//! and the decision-provider constructors it adds to `Prompt`.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

mod openai_responses;

use std::collections::BTreeMap;

use pyo3::prelude::*;
use pyo3::types::{PyMapping, PyModule};
use serde::de::DeserializeOwned;
use skald_prompt::{Prompt, PromptBuilderError, ResponseFormat};
use wyrd_client::verify::{
    DecisionQuestion, GeminiDecisionsOptions, GoogleDecisionsInput, GoogleDecisionsQuestion,
    JevPromptOptions, JevQuestion,
};
use wyrd_utils::py::WyrdPyResult;

use crate::observe::{invalid_argument, json_value};

/// The canonical Verdict format, optionally requiring custom `data`
/// described by a Pydantic model class or a JSON Schema, normalized as a
/// Prompt's structured output is.
///
/// # Errors
/// Raises `WyrdError` when `data` is neither a model class nor a JSON Schema
/// object.
#[pyfunction]
#[pyo3(signature = (data = None))]
fn verdict(data: Option<&Bound<'_, PyAny>>) -> WyrdPyResult<ResponseFormat> {
    let Some(data) = data.filter(|data| !data.is_none()) else {
        return Ok(ResponseFormat::verdict(None));
    };
    let serde_json::Value::Object(schema) = skald_prompt::prompt::output_schema_from_py(data)?
    else {
        return Err(PromptBuilderError::InvalidResponseSchema.into());
    };
    Ok(ResponseFormat::verdict(Some(schema)))
}

/// A TypeSafe Jev `system_one` Prompt asking `questions` about `state`,
/// usually a `${name}` placeholder bound per call.
///
/// Each question is a `wyrd.prompt.decisions` model, lowered by the shared
/// Rust builder (Noul criteria to Jev's `{"true", "false"}`), or a native Jev
/// question mapping, kept as authored; one map may mix both.
///
/// # Errors
/// Raises `WyrdError` (`WYRD_SPEC_400_VALIDATION`) naming `questions.<key>`
/// for a question that is neither form, and the builder's error for a blank
/// model or a broken Jev bound.
#[pyfunction]
#[pyo3(signature = (model, *, state, questions))]
fn jev(model: String, state: String, questions: &Bound<'_, PyMapping>) -> WyrdPyResult<Prompt> {
    let questions = native_questions::<JevQuestion>(questions)?;
    Ok(skald_prompt::jev(
        model,
        JevPromptOptions { state, questions },
    )?)
}

/// A Google Gemini Decisions Prompt asking `questions` about `input`: text,
/// usually holding a `${name}` placeholder bound per call, or a native
/// Decisions content block or list of blocks whose `${media:name}`
/// placeholders bind media.
///
/// Each question is a `wyrd.prompt.decisions` model, lowered by the shared
/// Rust builder (Noul criteria to Google's `true_description` and
/// `false_description`), or a native Decisions question mapping, kept as
/// authored; one map may mix both.
///
/// # Errors
/// Raises `WyrdError` (`WYRD_SPEC_400_VALIDATION`) naming `input` or
/// `questions.<key>` for a value that is no native form, and the builder's
/// error for a blank model or a broken Decisions bound.
#[pyfunction]
#[pyo3(signature = (model, *, input, questions))]
fn gemini_decisions(
    model: String,
    input: &Bound<'_, PyAny>,
    questions: &Bound<'_, PyMapping>,
) -> WyrdPyResult<Prompt> {
    let input =
        serde_json::from_value::<GoogleDecisionsInput>(json_value(input.py(), "input", input)?)
            .map_err(|error| invalid_argument("input", error))?;
    let questions = native_questions::<GoogleDecisionsQuestion>(questions)?;
    Ok(skald_prompt::gemini_decisions(
        model,
        GeminiDecisionsOptions { input, questions },
    )?)
}

/// Each of `questions` as the provider's native question `Q`: a typed
/// `wyrd.prompt.decisions` model lowers through `Q`'s shared conversion, and
/// a mapping decodes as `Q` itself, never as another provider's question.
///
/// # Errors
/// Raises `WyrdError` (`WYRD_SPEC_400_VALIDATION`) naming `questions.<key>`
/// for a question that is neither form.
fn native_questions<Q>(questions: &Bound<'_, PyMapping>) -> WyrdPyResult<BTreeMap<String, Q>>
where
    Q: DeserializeOwned + From<DecisionQuestion>,
{
    let py = questions.py();
    questions
        .items()?
        .iter()
        .map(|entry| {
            let (name, question): (String, Bound<'_, PyAny>) = entry.extract()?;
            let field = format!("questions.{name}");
            let value = json_value(py, &field, &question)?;
            let native = if question.hasattr("model_dump_json")? {
                serde_json::from_value::<DecisionQuestion>(value).map(Q::from)
            } else {
                serde_json::from_value::<Q>(value)
            }
            .map_err(|error| invalid_argument(&field, error))?;
            Ok((name, native))
        })
        .collect()
}

/// The standard code review report format, `code_review`, whose fixed
/// schema GitHub delivery renders.
#[pyfunction]
fn code_review() -> ResponseFormat {
    ResponseFormat::code_review()
}

/// Register the shared Prompt classes and the Responses views on `module`, add `verdict` and
/// `code_review` to its `ResponseFormat` and `jev` and `gemini_decisions` to
/// its `Prompt` as static
/// methods, so they and each class's other constructors share one class
/// identity.
///
/// # Errors
/// Propagates the Python error from registration or attribute assignment.
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    skald_prompt::register_prompt(module)?;
    openai_responses::register(module)?;
    let py = module.py();
    let staticmethod = py.import("builtins")?.getattr("staticmethod")?;
    let format = module.getattr("ResponseFormat")?;
    format.setattr(
        "verdict",
        staticmethod.call1((wrap_pyfunction!(verdict, module)?,))?,
    )?;
    format.setattr(
        "code_review",
        staticmethod.call1((wrap_pyfunction!(code_review, module)?,))?,
    )?;
    let prompt = module.getattr("Prompt")?;
    prompt.setattr(
        "jev",
        staticmethod.call1((wrap_pyfunction!(jev, module)?,))?,
    )?;
    prompt.setattr(
        "gemini_decisions",
        staticmethod.call1((wrap_pyfunction!(gemini_decisions, module)?,))?,
    )
}
