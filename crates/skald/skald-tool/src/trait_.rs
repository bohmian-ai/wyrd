use async_trait::async_trait;
use serde_json::Value;
use skald_spec::MediaRef;

use crate::toolerror::ToolError;

/// What one tool call returns to the model: its JSON value, text or
/// structured, and any media, such as an image, the model should see beside
/// it.
///
/// Media stays typed from the tool to the provider request, so an image
/// reaches the model as the provider's own image content rather than as
/// base64 text inside the JSON value.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolOutput {
    /// The JSON result: a string for text, any other value for structured
    /// content.
    pub value: Value,
    /// Media returned with the value, in the tool's order.
    pub media: Vec<MediaRef>,
}

impl From<Value> for ToolOutput {
    /// A JSON result with no media.
    fn from(value: Value) -> Self {
        Self {
            value,
            media: Vec::new(),
        }
    }
}

/// Executable JSON-in tool contract used by Skald agents.
#[async_trait]
pub trait AgentTool: Send + Sync + 'static {
    /// Stable tool name used in provider-native tool calls.
    fn name(&self) -> &str;

    /// Human-readable tool description sent to providers.
    fn description(&self) -> &str;

    /// JSON Schema for arguments accepted by this tool.
    fn input_schema(&self) -> Value;

    /// JSON Schema for values returned by this tool.
    fn output_schema(&self) -> Value;

    /// Invokes the tool with provider-emitted JSON arguments.
    async fn invoke(&self, args: Value) -> Result<Value, ToolError>;

    /// Invokes the tool for the provider tool call `call_id`.
    ///
    /// A tool whose effect must stay idempotent across a repeated provider
    /// call can key it by the call's identity. Every other tool ignores it
    /// and runs [`Self::invoke`].
    ///
    /// # Errors
    /// Returns the tool's [`ToolError`].
    async fn invoke_call(&self, call_id: &str, args: Value) -> Result<Value, ToolError> {
        let _ = call_id;
        self.invoke(args).await
    }

    /// Invokes the tool for the provider tool call `call_id` and returns its
    /// value with any media.
    ///
    /// The Agent loop calls this. A tool that returns media implements it;
    /// every other tool keeps the default, which is [`Self::invoke_call`]
    /// with no media.
    ///
    /// # Errors
    /// Returns the tool's [`ToolError`].
    async fn invoke_content(&self, call_id: &str, args: Value) -> Result<ToolOutput, ToolError> {
        self.invoke_call(call_id, args).await.map(ToolOutput::from)
    }
}
