from collections.abc import Mapping, Sequence
from typing import Any

from .._wyrd import JsonDict, PathLike, WyrdError
from ..cards import CardRef

class MediaRef:
    """Image or document content to bind into a ``${media:name}`` placeholder.

    Build one with a static constructor and pass it to ``Prompt.bind_media()``.
    Text placeholders (``${name}`` or ``{{name}}``) and media placeholders
    (``${media:name}``) are separate namespaces.

    Provider support is checked at bind time:

    - OpenAI Chat: image URL, base64, and file id; document base64 and file
      id. Document URLs are rejected.
    - OpenAI Responses: image URL and base64; image or document file id.
      Document URLs and document base64 are rejected.
    - Anthropic: every kind and source.
    - Gemini and Vertex: base64 data, and file URIs with a ``mime_type``. A URL
      must be ``gs://`` or a ``https://generativelanguage.googleapis.com/v1/``
      or ``/v1beta/`` file API URL, with a ``mime_type``.

    Attributes:
        kind: ``"image"`` or ``"document"``.
        source_type: ``"url"``, ``"base64"``, or ``"file"``.

    Examples:
        >>> from wyrd import MediaRef, Prompt
        >>> prompt = Prompt("see: ${media:logo}", "gpt-4o", provider="openai")
        >>> bound = prompt.bind_media("logo", MediaRef.image_url("https://x/logo.png"))
        >>> assert bound.media_variables == []
    """

    kind: str
    source_type: str

    @staticmethod
    def image_url(url: str, *, mime_type: str | None = ...) -> MediaRef:
        """Reference an image by a URL the provider can fetch.

        Args:
            url: the image URL, or for Gemini and Vertex a ``gs://`` or Gemini
                file API URI.
            mime_type: the image MIME type. Gemini and Vertex require it;
                other providers ignore it.


        Returns:
            the image reference.
        """
        ...

    @staticmethod
    def image_bytes(mime_type: str, data: bytes) -> MediaRef:
        """Reference an image from raw bytes, base64-encoded immediately.

        Args:
            mime_type: the image MIME type, such as ``image/png``.
            data: the raw image bytes; they are not retained.


        Returns:
            the image reference.
        """
        ...

    @staticmethod
    def image_base64(mime_type: str, data: str) -> MediaRef:
        """Reference an image from base64 text.

        Args:
            mime_type: the image MIME type, such as ``image/png``.
            data: the base64 payload, without a ``data:`` prefix.


        Returns:
            the image reference.
        """
        ...

    @staticmethod
    def image_file(uri: str, *, mime_type: str | None = ...) -> MediaRef:
        """Reference an image already uploaded to the provider.

        Args:
            uri: an OpenAI or Anthropic file id, or a Gemini or Vertex file URI.
            mime_type: the image MIME type. Gemini and Vertex require it.


        Returns:
            the image reference.
        """
        ...

    @staticmethod
    def image_path(path: PathLike) -> MediaRef:
        """Read a local image file now and reference it as base64 data.

        The MIME type comes from the extension: ``png``, ``jpg``, ``jpeg``,
        ``gif``, or ``webp``.

        Args:
            path: a regular file (not a directory or symlink) of at most
                20 MiB.

        Returns:
            the image reference, holding the base64 file content.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_MEDIA_NOT_REGULAR_FILE``,
                ``WYRD_PROMPT_400_MEDIA_TOO_LARGE``,
                ``WYRD_PROMPT_400_MEDIA_INVALID_EXTENSION``, or
                ``WYRD_PROMPT_500_MEDIA_IO`` when the file cannot be read.
        """
        ...

    @staticmethod
    def document_url(url: str, *, mime_type: str | None = ...) -> MediaRef:
        """Reference a document by a URL the provider can fetch.

        OpenAI Chat and Responses reject document URLs when bound.

        Args:
            url: the document URL, or for Gemini and Vertex a ``gs://`` or
                Gemini file API URI.
            mime_type: the document MIME type. Gemini and Vertex require it.


        Returns:
            the document reference.
        """
        ...

    @staticmethod
    def document_bytes(mime_type: str, data: bytes) -> MediaRef:
        """Reference a document from raw bytes, base64-encoded immediately.

        Args:
            mime_type: the document MIME type, such as ``application/pdf``.
            data: the raw document bytes; they are not retained.


        Returns:
            the document reference.
        """
        ...

    @staticmethod
    def document_base64(mime_type: str, data: str) -> MediaRef:
        """Reference a document from base64 text.

        Args:
            mime_type: the document MIME type, such as ``application/pdf``.
            data: the base64 payload, without a ``data:`` prefix.


        Returns:
            the document reference.
        """
        ...

    @staticmethod
    def document_file(uri: str, *, mime_type: str | None = ...) -> MediaRef:
        """Reference a document already uploaded to the provider.

        Args:
            uri: an OpenAI or Anthropic file id, or a Gemini or Vertex file URI.
            mime_type: the document MIME type. Gemini and Vertex require it.


        Returns:
            the document reference.
        """
        ...

    @staticmethod
    def document_path(path: PathLike) -> MediaRef:
        """Read a local document file now and reference it as base64 data.

        The MIME type comes from the extension: ``pdf``, ``txt``, ``md``,
        ``json``, ``csv``, ``html``, or ``htm``. Size and file rules are as
        for ``MediaRef.image_path()``.

        Args:
            path: a regular file (not a directory or symlink) of at most
                20 MiB.

        Returns:
            the document reference, holding the base64 file content.

        Raises:
            WyrdError: as for ``MediaRef.image_path()``.
        """
        ...

    def __repr__(self) -> str:
        """Show ``kind`` and ``source_type`` only, never the payload or URL."""
        ...

class ProviderRequest:
    """A provider-native request, as returned by ``Prompt.render()``.

    Use the accessor matching the provider for typed field access, or
    ``model_dump()`` for any request, including raw passthrough requests.

    Attributes:
        provider: the request dialect's default provider, such as
            ``"google"`` for a Vertex body; ``Prompt.provider`` names the
            dispatch destination.
        messages: the native messages or content turns as dictionaries; for
            OpenAI Responses, the input items. Empty for raw requests.
        message: the last entry of ``messages``, or ``None``.
        system: the native system field: the system messages for OpenAI Chat,
            ``instructions`` for OpenAI Responses, ``system`` for Anthropic,
            ``system_instruction`` for Gemini and Vertex; ``None`` when unset.
    """

    provider: str
    messages: list[JsonDict]
    message: JsonDict | None
    system: Any

    def model_dump(self) -> JsonDict:
        """Return the native provider request as a dictionary."""
        ...

    def model_dump_json(self) -> str:
        """Return the native provider request as a JSON string."""
        ...

    def openai(self) -> OpenAiChatRequest:
        """Return the typed OpenAI Chat Completions view.

        Also used for custom OpenAI-compatible providers.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_PROVIDER_MISMATCH`` when this is not
                an OpenAI Chat request. The other accessors raise the same way.
        """
        ...

    def openai_responses(self) -> OpenAiResponsesRequest:
        """Return the typed OpenAI Responses view."""
        ...

    def anthropic(self) -> AnthropicMessagesRequest:
        """Return the typed Anthropic Messages view."""
        ...

    def gemini(self) -> GeminiRequest:
        """Return the typed Gemini GenerateContent view."""
        ...

    def __str__(self) -> str:
        """Return the request as pretty-printed JSON."""
        ...

class ProviderResponse:
    """A provider-native response with typed per-provider views."""

    @property
    def provider(self) -> str:
        """The response dialect's default provider, such as ``"google"`` for a Vertex body.

        OpenAI Chat and OpenAI Responses both report ``"openai"``.
        ``Prompt.provider`` names the dispatch destination.
        """
        ...
    def openai(self) -> OpenAiChatResponse:
        """Return the typed OpenAI Chat Completions view.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_PROVIDER_MISMATCH`` when the response
                is from another API. The other accessors raise the same way.
        """
        ...
    def openai_responses(self) -> OpenAiResponsesResponse:
        """Return the typed OpenAI Responses view."""
        ...
    def anthropic(self) -> AnthropicMessagesResponse:
        """Return the typed Anthropic Messages view."""
        ...
    def gemini(self) -> GeminiResponse:
        """Return the typed Gemini GenerateContent view."""
        ...
    def model_dump(self) -> JsonDict:
        """Return the native provider response as a dictionary."""
        ...
    def model_dump_json(self) -> str:
        """Return the native provider response as a JSON string."""
        ...

class OpenAiChatRequest:
    """Read-only view of an OpenAI Chat Completions request."""

    @property
    def model(self) -> str:
        """The ``model`` field."""
        ...
    @property
    def messages(self) -> list[OpenAiChatMessage]:
        """The ``messages`` list, in order."""
        ...
    @property
    def stream(self) -> bool | None:
        """The ``stream`` flag, or ``None`` when unset."""
        ...
    @property
    def parallel_tool_calls(self) -> bool | None:
        """The ``parallel_tool_calls`` flag, or ``None`` when unset."""
        ...

class OpenAiChatResponse:
    """Read-only view of an OpenAI Chat Completions response."""

    @property
    def id(self) -> str:
        """The completion ``id``."""
        ...
    @property
    def object(self) -> str:
        """The ``object`` type, ``"chat.completion"`` from OpenAI."""
        ...
    @property
    def created(self) -> int:
        """The ``created`` Unix timestamp in seconds."""
        ...
    @property
    def model(self) -> str:
        """The ``model`` that produced the completion."""
        ...
    @property
    def system_fingerprint(self) -> str | None:
        """The ``system_fingerprint`` backend configuration id."""
        ...
    @property
    def service_tier(self) -> str | None:
        """The ``service_tier`` that served the request."""
        ...
    @property
    def usage(self) -> OpenAiUsage | None:
        """The token ``usage``, or ``None`` when the provider omitted it."""
        ...
    @property
    def choices(self) -> list[OpenAiChatChoice]:
        """The ``choices`` list."""
        ...

class OpenAiChatChoice:
    """One entry of an OpenAI Chat response's ``choices``."""

    @property
    def index(self) -> int:
        """The choice ``index``."""
        ...
    @property
    def finish_reason(self) -> str | None:
        """The ``finish_reason``, such as ``"stop"``, ``"length"``, or ``"tool_calls"``."""
        ...
    @property
    def message(self) -> OpenAiChatMessage:
        """The generated ``message``."""
        ...
    @property
    def logprobs(self) -> OpenAiChatLogprobs | None:
        """The ``logprobs``, or ``None`` when not requested."""
        ...

class OpenAiChatMessage:
    """One OpenAI Chat message, from a request's ``messages`` or a response choice."""

    @property
    def role(self) -> str:
        """The ``role``: ``"system"``, ``"user"``, ``"assistant"``, ``"tool"``, or another."""
        ...
    @property
    def content(self) -> OpenAiMessageContent | None:
        """The ``content``, or ``None`` when absent."""
        ...
    @property
    def name(self) -> str | None:
        """The participant ``name``."""
        ...
    @property
    def tool_calls(self) -> list[OpenAiToolCall] | None:
        """The assistant ``tool_calls``, or ``None`` when absent."""
        ...
    @property
    def tool_call_id(self) -> str | None:
        """The ``tool_call_id`` a ``tool`` message answers."""
        ...
    @property
    def refusal(self) -> str | None:
        """The assistant ``refusal`` text."""
        ...
    @property
    def annotations(self) -> list[OpenAiMessageAnnotation]:
        """The ``annotations`` list, empty when absent."""
        ...
    @property
    def audio(self) -> OpenAiMessageAudio | None:
        """The assistant ``audio`` output, or ``None`` when absent."""
        ...

class OpenAiMessageContent:
    """OpenAI Chat message content: either a string or a list of parts."""

    @property
    def kind(self) -> str:
        """``"text"`` or ``"parts"``."""
        ...
    def as_text(self) -> str:
        """Return the string content.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_PROVIDER_MISMATCH`` when ``kind`` is
                not ``"text"``. Every ``as_*`` accessor in this module raises
                the same way for the wrong variant.
        """
        ...
    def as_parts(self) -> list[OpenAiContentPart]:
        """Return the content parts when ``kind`` is ``"parts"``."""
        ...

class OpenAiContentPart:
    """One part of OpenAI Chat message content."""

    @property
    def kind(self) -> str:
        """``"text"``, ``"image_url"``, ``"input_audio"``, or ``"file"``."""
        ...
    def as_text(self) -> str:
        """Return the ``text`` of a ``"text"`` part."""
        ...
    def as_image_url(self) -> OpenAiImageUrl:
        """Return the ``image_url`` of an ``"image_url"`` part."""
        ...
    def as_input_audio(self) -> OpenAiInputAudio:
        """Return the ``input_audio`` of an ``"input_audio"`` part."""
        ...
    def as_file(self) -> OpenAiFilePart:
        """Return the ``file`` of a ``"file"`` part."""
        ...

class OpenAiImageUrl:
    """The ``image_url`` object of an OpenAI Chat image part."""

    @property
    def url(self) -> str:
        """The image ``url``, possibly a ``data:`` URL."""
        ...
    @property
    def detail(self) -> str | None:
        """The ``detail`` level, such as ``"low"``, ``"high"``, or ``"auto"``."""
        ...

class OpenAiInputAudio:
    """The ``input_audio`` object of an OpenAI Chat audio part."""

    @property
    def data(self) -> str:
        """The base64 audio ``data``."""
        ...
    @property
    def format(self) -> str:
        """The audio ``format``, such as ``"wav"`` or ``"mp3"``."""
        ...

class OpenAiFilePart:
    """The ``file`` object of an OpenAI Chat file part."""

    @property
    def file_id(self) -> str | None:
        """The uploaded ``file_id``."""
        ...
    @property
    def file_data(self) -> str | None:
        """The inline ``file_data``, a base64 ``data:`` URL."""
        ...
    @property
    def filename(self) -> str | None:
        """The ``filename``."""
        ...

class OpenAiToolCall:
    """One entry of an OpenAI Chat assistant message's ``tool_calls``."""

    @property
    def id(self) -> str:
        """The tool call ``id``; a ``tool`` message answers it by this id."""
        ...
    @property
    def kind(self) -> str:
        """The call ``type``, such as ``"function"``."""
        ...
    @property
    def function(self) -> OpenAiToolFunctionCall:
        """The called ``function``."""
        ...

class OpenAiToolFunctionCall:
    """The ``function`` object of an OpenAI Chat tool call."""

    @property
    def name(self) -> str:
        """The function ``name``."""
        ...
    @property
    def arguments(self) -> str:
        """The ``arguments`` as the model's JSON string, not parsed."""
        ...

class OpenAiMessageAnnotation:
    """One entry of an OpenAI Chat message's ``annotations``."""

    @property
    def kind(self) -> str:
        """The annotation ``type``, such as ``"url_citation"``."""
        ...
    @property
    def url_citation(self) -> OpenAiUrlCitation:
        """The ``url_citation`` object."""
        ...

class OpenAiUrlCitation:
    """A web citation inside an OpenAI Chat message."""

    @property
    def url(self) -> str:
        """The cited ``url``."""
        ...
    @property
    def title(self) -> str:
        """The cited page ``title``."""
        ...
    @property
    def start_index(self) -> int:
        """The ``start_index`` of the cited span in the message content."""
        ...
    @property
    def end_index(self) -> int:
        """The ``end_index`` of the cited span in the message content."""
        ...

class OpenAiMessageAudio:
    """The ``audio`` output of an OpenAI Chat assistant message."""

    @property
    def id(self) -> str:
        """The audio response ``id``."""
        ...
    @property
    def expires_at(self) -> int:
        """The ``expires_at`` Unix timestamp after which the audio is unavailable."""
        ...
    @property
    def data(self) -> str:
        """The base64 audio ``data``."""
        ...
    @property
    def transcript(self) -> str:
        """The audio ``transcript``."""
        ...

class OpenAiUsage:
    """The ``usage`` object of an OpenAI Chat response."""

    @property
    def prompt_tokens(self) -> int:
        """The ``prompt_tokens`` count."""
        ...
    @property
    def completion_tokens(self) -> int:
        """The ``completion_tokens`` count."""
        ...
    @property
    def total_tokens(self) -> int:
        """The ``total_tokens`` count."""
        ...
    @property
    def prompt_tokens_details(self) -> OpenAiPromptTokensDetails | None:
        """The ``prompt_tokens_details`` breakdown, when present."""
        ...
    @property
    def completion_tokens_details(self) -> OpenAiCompletionTokensDetails | None:
        """The ``completion_tokens_details`` breakdown, when present."""
        ...

class OpenAiPromptTokensDetails:
    """The ``prompt_tokens_details`` of an OpenAI Chat usage object."""

    @property
    def audio_tokens(self) -> int:
        """The ``audio_tokens`` count."""
        ...
    @property
    def cached_tokens(self) -> int:
        """The ``cached_tokens`` count served from the prompt cache."""
        ...

class OpenAiCompletionTokensDetails:
    """The ``completion_tokens_details`` of an OpenAI Chat usage object."""

    @property
    def accepted_prediction_tokens(self) -> int:
        """The ``accepted_prediction_tokens`` count."""
        ...
    @property
    def audio_tokens(self) -> int:
        """The ``audio_tokens`` count."""
        ...
    @property
    def reasoning_tokens(self) -> int:
        """The ``reasoning_tokens`` count."""
        ...
    @property
    def rejected_prediction_tokens(self) -> int:
        """The ``rejected_prediction_tokens`` count."""
        ...

class OpenAiChatLogprobs:
    """The ``logprobs`` of an OpenAI Chat choice."""

    @property
    def content(self) -> list[Any]:
        """The per-token ``content`` entries as dictionaries; empty when absent."""
        ...
    @property
    def refusal(self) -> list[Any]:
        """The per-token ``refusal`` entries as dictionaries; empty when absent."""
        ...

class AnthropicMessagesRequest:
    """Read-only view of an Anthropic Messages request."""

    @property
    def model(self) -> str:
        """The ``model`` field."""
        ...

class AnthropicMessagesResponse:
    """Read-only view of an Anthropic Messages response."""

    @property
    def id(self) -> str:
        """The message ``id``."""
        ...
    @property
    def model(self) -> str:
        """The ``model`` that produced the message."""
        ...
    @property
    def role(self) -> str:
        """The message ``role``, ``"assistant"`` from Anthropic."""
        ...
    @property
    def stop_reason(self) -> str | None:
        """The ``stop_reason``.

        One of ``"end_turn"``, ``"max_tokens"``, ``"stop_sequence"``,
        ``"tool_use"``, ``"pause_turn"``, or ``"refusal"``.
        """
        ...
    @property
    def stop_sequence(self) -> str | None:
        """The ``stop_sequence`` that ended generation, if any."""
        ...
    @property
    def usage(self) -> AnthropicUsage:
        """The token ``usage``."""
        ...

class AnthropicMessage:
    """One entry of an Anthropic Messages request's ``messages``."""

    @property
    def role(self) -> str:
        """The ``role``, ``"user"`` or ``"assistant"``."""
        ...
    @property
    def content(self) -> list[AnthropicContentBlock]:
        """The ``content`` blocks."""
        ...

class AnthropicContentBlock:
    """One content block of an Anthropic message."""

    @property
    def kind(self) -> str:
        """The block ``type``.

        One of ``"text"``, ``"image"``, ``"document"``, ``"thinking"``,
        ``"redacted_thinking"``, ``"tool_use"``, or ``"tool_result"``.
        """
        ...
    def as_text(self) -> str:
        """Return the ``text`` of a ``"text"`` block.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_PROVIDER_MISMATCH`` for another kind.
        """
        ...

class AnthropicUsage:
    """The ``usage`` object of an Anthropic Messages response."""

    @property
    def input_tokens(self) -> int:
        """The ``input_tokens`` count."""
        ...
    @property
    def output_tokens(self) -> int:
        """The ``output_tokens`` count."""
        ...
    @property
    def cache_creation_input_tokens(self) -> int:
        """The ``cache_creation_input_tokens`` count written to the prompt cache."""
        ...
    @property
    def cache_read_input_tokens(self) -> int:
        """The ``cache_read_input_tokens`` count read from the prompt cache."""
        ...

class GeminiRequest:
    """Read-only view of a Gemini GenerateContent request."""

    @property
    def contents(self) -> list[GoogleContent]:
        """The ``contents`` turns, in order."""
        ...

class GeminiResponse:
    """Read-only view of a Gemini GenerateContent response."""

    @property
    def candidates(self) -> list[GoogleCandidate]:
        """The ``candidates`` list."""
        ...
    @property
    def usage_metadata(self) -> GoogleUsageMetadata | None:
        """The ``usageMetadata`` token counts, or ``None`` when omitted."""
        ...

class GoogleContent:
    """One Gemini or Vertex content turn."""

    @property
    def role(self) -> str:
        """The turn ``role``, such as ``"user"``, ``"model"``, or ``"function"``."""
        ...
    @property
    def parts(self) -> list[GooglePart]:
        """The turn ``parts``."""
        ...

class GooglePart:
    """One part of a Gemini or Vertex content turn."""

    @property
    def kind(self) -> str:
        """The part variant.

        One of ``"text"``, ``"inline_data"``, ``"file_data"``,
        ``"function_call"``, ``"function_response"``, ``"thought"``,
        ``"executable_code"``, or ``"code_execution_result"``.
        """
        ...
    def as_text(self) -> str:
        """Return the ``text`` of a ``"text"`` part.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_PROVIDER_MISMATCH`` for another kind.
        """
        ...

class GoogleCandidate:
    """One Gemini or Vertex response candidate."""

    @property
    def finish_reason(self) -> str | None:
        """The ``finishReason``, lowercased.

        One of ``"stop"``, ``"max_tokens"``, ``"safety"``, ``"recitation"``,
        ``"language"``, ``"other"``, ``"blocklist"``, ``"prohibited_content"``,
        ``"spii"``, ``"malformed_function_call"``, or ``"unspecified"``.
        """
        ...
    @property
    def index(self) -> int | None:
        """The candidate ``index``."""
        ...

class GoogleUsageMetadata:
    """The ``usageMetadata`` of a Gemini or Vertex response."""

    @property
    def prompt_token_count(self) -> int:
        """The ``promptTokenCount``."""
        ...
    @property
    def candidates_token_count(self) -> int:
        """The ``candidatesTokenCount`` across all candidates."""
        ...
    @property
    def total_token_count(self) -> int:
        """The ``totalTokenCount``."""
        ...

class OpenAiResponsesRequest:
    """Read-only view of an OpenAI Responses request."""

    @property
    def model(self) -> str:
        """The ``model`` field."""
        ...
    @property
    def input(self) -> list[OpenAiResponseItem]:
        """The ``input`` items; text shorthand input is shown as its one user message."""
        ...
    @property
    def instructions(self) -> str | None:
        """The ``instructions`` system text, or ``None`` when unset."""
        ...
    @property
    def text(self) -> OpenAiResponsesText | None:
        """The ``text`` output configuration, or ``None`` when unset."""
        ...
    @property
    def tools(self) -> list[OpenAiResponsesTool]:
        """The ``tools`` list, empty when unset."""
        ...
    @property
    def tool_choice(self) -> OpenAiResponsesToolChoice | None:
        """The ``tool_choice``, or ``None`` when unset."""
        ...
    @property
    def parallel_tool_calls(self) -> bool | None:
        """The ``parallel_tool_calls`` flag, or ``None`` when unset."""
        ...
    @property
    def previous_response_id(self) -> str | None:
        """The ``previous_response_id`` this request continues, or ``None``."""
        ...
    @property
    def stream(self) -> bool | None:
        """The ``stream`` flag, or ``None`` when unset."""
        ...
    @property
    def settings(self) -> OpenAiResponsesSettings:
        """The generation settings sent with the request."""
        ...

class OpenAiResponseItem:
    """One OpenAI Responses ``input`` item."""

    @property
    def kind(self) -> str:
        """``"message"``, ``"function_call"``, ``"function_call_output"``,
        ``"reasoning"``, ``"input_file"``, or ``"input_image"``."""
        ...
    def as_message_role(self) -> str:
        """Return the ``role`` of a ``"message"`` item.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_PROVIDER_MISMATCH`` for the wrong
                ``kind``, as every ``as_*`` accessor here does.
        """
        ...
    def as_function_call_name(self) -> str:
        """Return the function ``name`` of a ``"function_call"`` item."""
        ...
    def as_function_call_namespace(self) -> str | None:
        """Return the ``namespace`` of a ``"function_call"`` item, or ``None`` for
        an ordinary function."""
        ...
    def as_function_call_arguments(self) -> str:
        """Return the JSON ``arguments`` string of a ``"function_call"`` item."""
        ...
    def as_function_call_output(self) -> str:
        """Return the ``output`` of a ``"function_call_output"`` item as text.

        A content-parts output returns the concatenated text of its
        ``input_text`` and ``output_text`` parts, with no separator; non-text
        parts are omitted.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_PROVIDER_MISMATCH`` when the item is
                not a ``"function_call_output"``.
        """
        ...

class OpenAiResponsesSettings:
    """Generation settings of an OpenAI Responses request."""

    @property
    def temperature(self) -> float | None:
        """The sampling ``temperature``, or ``None`` when unset."""
        ...
    @property
    def top_p(self) -> float | None:
        """The nucleus sampling ``top_p``, or ``None`` when unset."""
        ...
    @property
    def max_output_tokens(self) -> int | None:
        """The ``max_output_tokens`` limit, or ``None`` when unset."""
        ...
    @property
    def reasoning(self) -> OpenAiReasoning | None:
        """The ``reasoning`` configuration, or ``None`` when unset."""
        ...
    @property
    def store(self) -> bool | None:
        """The ``store`` flag, or ``None`` when unset."""
        ...
    @property
    def metadata(self) -> dict[str, Any] | None:
        """The request ``metadata``, or ``None`` when unset."""
        ...
    @property
    def extra(self) -> dict[str, Any]:
        """Provider fields Wyrd does not model, passed through unchanged."""
        ...

class OpenAiResponsesText:
    """The ``text`` output configuration of an OpenAI Responses request."""

    @property
    def format_kind(self) -> str | None:
        """``"text"``, ``"json_object"``, or ``"json_schema"``; ``None`` when unset."""
        ...

class OpenAiReasoning:
    """The ``reasoning`` configuration of an OpenAI Responses request."""

    @property
    def effort(self) -> str | None:
        """``"none"``, ``"minimal"``, ``"low"``, ``"medium"``, ``"high"``, or ``"xhigh"``."""
        ...
    @property
    def summary(self) -> str | None:
        """``"auto"``, ``"concise"``, or ``"detailed"``; ``None`` when unset."""
        ...

class OpenAiResponsesTool:
    """One entry of an OpenAI Responses request's ``tools``."""

    @property
    def kind(self) -> str:
        """``"function"``, ``"namespace"``, ``"web_search_preview"``,
        ``"file_search"``, ``"code_interpreter"``, ``"image_generation"``, ``"mcp"``,
        or ``"custom"``."""
        ...
    def as_function_name(self) -> str:
        """Return the ``name`` of a ``"function"`` tool."""
        ...
    def as_namespace_name(self) -> str:
        """Return the ``name`` of a ``"namespace"`` tool."""
        ...
    def as_namespace_function_names(self) -> list[str]:
        """Return the names of a ``"namespace"`` tool's functions, in declared
        order and without the namespace."""
        ...
    def as_mcp_server_label(self) -> str:
        """Return the ``server_label`` of an ``"mcp"`` tool."""
        ...
    def as_custom_name(self) -> str:
        """Return the ``name`` of a ``"custom"`` tool."""
        ...

class OpenAiResponsesToolChoice:
    """The ``tool_choice`` of an OpenAI Responses request."""

    @property
    def kind(self) -> str:
        """``"mode"``, ``"allowed"``, ``"hosted"``, ``"function"``, ``"mcp"``,
        ``"custom"``, ``"apply_patch"``, or ``"shell"``."""
        ...
    def as_mode(self) -> str:
        """Return ``"none"``, ``"auto"``, or ``"required"`` for a ``"mode"`` choice."""
        ...
    def as_hosted(self) -> OpenAiResponsesHostedToolChoice:
        """Return a ``"hosted"`` choice."""
        ...
    def as_function_choice(self) -> OpenAiResponsesFunctionToolChoice:
        """Return a ``"function"`` choice."""
        ...
    def as_allowed(self) -> OpenAiResponsesAllowedToolsChoice:
        """Return an ``"allowed"`` choice."""
        ...
    def as_mcp(self) -> OpenAiResponsesMcpToolChoice:
        """Return an ``"mcp"`` choice."""
        ...
    def as_custom_choice(self) -> OpenAiResponsesCustomToolChoice:
        """Return a ``"custom"`` choice."""
        ...
    def as_apply_patch(self) -> OpenAiResponsesApplyPatchToolChoice:
        """Return an ``"apply_patch"`` choice."""
        ...
    def as_shell(self) -> OpenAiResponsesShellToolChoice:
        """Return a ``"shell"`` choice."""
        ...

class OpenAiResponsesAllowedToolsChoice:
    """A ``tool_choice`` that limits the model to a subset of tools."""

    @property
    def kind(self) -> str:
        """Always ``"allowed_tools"``."""
        ...
    @property
    def mode(self) -> str:
        """``"auto"`` or ``"required"``."""
        ...

class OpenAiResponsesHostedToolChoice:
    """A ``tool_choice`` that forces one OpenAI-hosted tool."""

    @property
    def kind(self) -> str:
        """The hosted tool type, such as ``"file_search"`` or ``"code_interpreter"``."""
        ...

class OpenAiResponsesFunctionToolChoice:
    """A ``tool_choice`` that forces one function tool."""

    @property
    def kind(self) -> str:
        """Always ``"function"``."""
        ...
    @property
    def name(self) -> str:
        """The forced function ``name``."""
        ...

class OpenAiResponsesMcpToolChoice:
    """A ``tool_choice`` that forces a tool on one MCP server."""

    @property
    def kind(self) -> str:
        """Always ``"mcp"``."""
        ...
    @property
    def server_label(self) -> str:
        """The MCP ``server_label``."""
        ...
    @property
    def name(self) -> str | None:
        """The forced tool ``name``, or ``None`` for any tool on the server."""
        ...

class OpenAiResponsesCustomToolChoice:
    """A ``tool_choice`` that forces one custom tool."""

    @property
    def kind(self) -> str:
        """Always ``"custom"``."""
        ...
    @property
    def name(self) -> str:
        """The forced custom tool ``name``."""
        ...

class OpenAiResponsesApplyPatchToolChoice:
    """A ``tool_choice`` that forces the ``apply_patch`` tool."""

    @property
    def kind(self) -> str:
        """Always ``"apply_patch"``."""
        ...

class OpenAiResponsesShellToolChoice:
    """A ``tool_choice`` that forces the ``shell`` tool."""

    @property
    def kind(self) -> str:
        """Always ``"shell"``."""
        ...

class OpenAiResponsesResponse:
    """Read-only view of an OpenAI Responses response."""

    @property
    def id(self) -> str:
        """The response ``id``."""
        ...
    @property
    def object(self) -> str:
        """The ``object`` type, ``"response"`` from OpenAI."""
        ...
    @property
    def model(self) -> str:
        """The ``model`` that produced the response."""
        ...
    @property
    def status(self) -> str:
        """The response ``status``, such as ``"completed"`` or ``"incomplete"``."""
        ...
    @property
    def created_at(self) -> int:
        """The ``created_at`` Unix timestamp in seconds."""
        ...
    @property
    def previous_response_id(self) -> str | None:
        """The ``previous_response_id`` this response continues, or ``None``."""
        ...
    @property
    def usage(self) -> OpenAiResponsesUsage | None:
        """The token ``usage``, or ``None`` when omitted."""
        ...

class OpenAiResponsesUsage:
    """The ``usage`` object of an OpenAI Responses response."""

    @property
    def input_tokens(self) -> int:
        """The ``input_tokens`` count."""
        ...
    @property
    def output_tokens(self) -> int:
        """The ``output_tokens`` count."""
        ...
    @property
    def total_tokens(self) -> int:
        """The ``total_tokens`` count."""
        ...
    @property
    def input_tokens_details(self) -> OpenAiResponsesInputTokensDetails | None:
        """The ``input_tokens_details``, or ``None`` when omitted."""
        ...
    @property
    def output_tokens_details(self) -> OpenAiResponsesOutputTokensDetails | None:
        """The ``output_tokens_details``, or ``None`` when omitted."""
        ...

class OpenAiResponsesInputTokensDetails:
    """The ``input_tokens_details`` of an OpenAI Responses usage."""

    @property
    def cached_tokens(self) -> int:
        """The ``cached_tokens`` count."""
        ...

class OpenAiResponsesOutputTokensDetails:
    """The ``output_tokens_details`` of an OpenAI Responses usage."""

    @property
    def reasoning_tokens(self) -> int:
        """The ``reasoning_tokens`` count."""
        ...

class ResponseFormat:
    """A provider-independent output format, emitted into each provider's native field.

    OpenAI Chat writes ``response_format``, OpenAI Responses writes
    ``text.format``, Anthropic writes ``output_config`` (JSON Schema only),
    and Gemini and Vertex write ``generation_config.response_mime_type`` and
    ``response_json_schema``.
    """

    @staticmethod
    def text() -> ResponseFormat:
        """Request plain-text output.

        Returns:
            the plain-text format.
        """
        ...

    @staticmethod
    def json_object() -> ResponseFormat:
        """Request a JSON object without a schema.

        Anthropic has no such mode and sends no output constraint.

        Returns:
            the JSON-object format.
        """
        ...

    @staticmethod
    def json_schema(name: str, schema: JsonDict) -> ResponseFormat:
        """Request JSON output that matches a JSON Schema.

        Args:
            name: the schema name, sent to providers that require one.
            schema: a JSON Schema object, or a Pydantic model class whose
                ``model_json_schema()`` is used.

        Returns:
            the JSON Schema format.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_INVALID_RESPONSE_SCHEMA`` when the
                schema is not a JSON object.
        """
        ...

    @staticmethod
    def verdict(data: type | JsonDict | None = None) -> ResponseFormat:
        """Request the canonical Verdict: ``outcome``, ``reason`` and ``citations``.

        The native builder emits the Verdict schema; ``data`` adds a required
        object-valued ``data`` field with that schema.

        Args:
            data: a JSON Schema object, or a class whose ``model_json_schema()``
                is used, such as a Pydantic model; ``None`` for a plain Verdict.

        Returns:
            the Verdict format.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_INVALID_RESPONSE_SCHEMA`` when ``data``
                is not a JSON object schema.
        """
        ...

    @staticmethod
    def code_review() -> ResponseFormat:
        """Request the standard code review report: a summary and findings.

        The schema is fixed. GitHub delivery renders one such report from an
        execution as its Check and pull request review; the report never
        changes the verdict.

        Returns:
            the ``code_review`` format.
        """
        ...

    def to_dict(self) -> JsonDict:
        """Return ``{"type": ...}`` plus ``name`` and ``schema`` for JSON Schema; a named
        format is ``{"kind": name}`` plus its ``data`` schema when it has one."""
        ...

    def __str__(self) -> str:
        """Return ``to_dict()`` as pretty-printed JSON."""
        ...

class OpenAISettings:
    """OpenAI Chat Completions generation settings.

    Every argument is optional and maps to the same-named top-level request
    field; an omitted argument is left out of the request so the provider
    default applies. Unknown keyword arguments are kept and sent as extra
    top-level fields.
    """

    def __init__(
        self,
        *,
        temperature: float | None = ...,
        top_p: float | None = ...,
        max_tokens: int | None = ...,
        max_completion_tokens: int | None = ...,
        n: int | None = ...,
        stop: str | list[str] | None = ...,
        presence_penalty: float | None = ...,
        frequency_penalty: float | None = ...,
        seed: int | None = ...,
        logit_bias: Mapping[str, Any] | None = ...,
        user: str | None = ...,
        reasoning_effort: str | None = ...,
        modalities: list[str] | None = ...,
        audio: JsonDict | None = ...,
        prediction: JsonDict | None = ...,
        prompt_cache_key: str | None = ...,
        service_tier: str | None = ...,
        safety_identifier: str | None = ...,
        store: bool | None = ...,
        metadata: Mapping[str, Any] | None = ...,
        logprobs: bool | None = ...,
        top_logprobs: int | None = ...,
        **extra: Any,
    ) -> None:
        """Create OpenAI Chat settings.

        Args:
            temperature: sampling temperature.
            top_p: nucleus sampling probability.
            max_tokens: legacy output-token cap.
            max_completion_tokens: output-token cap, including reasoning tokens.
            n: number of choices to generate.
            stop: one stop sequence or a list of them.
            presence_penalty: presence penalty.
            frequency_penalty: frequency penalty.
            seed: best-effort deterministic sampling seed.
            logit_bias: token id to bias value.
            user: end-user identifier.
            reasoning_effort: ``"none"``, ``"minimal"``, ``"low"``, ``"medium"``,
                ``"high"``, or ``"xhigh"``.
            modalities: output modalities, each ``"text"`` or ``"audio"``.
            audio: audio output settings, ``{"voice": ..., "format": ...}``.
            prediction: predicted output content.
            prompt_cache_key: prompt cache key. Takes precedence over the
                ``cache`` argument of ``Prompt()``.
            service_tier: service tier.
            safety_identifier: end-user safety identifier.
            store: whether OpenAI may store the completion.
            metadata: request metadata object.
            logprobs: whether to return token log probabilities.
            top_logprobs: number of most likely tokens to return per position.
            **extra: other Chat Completions fields, sent unchanged.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_SETTINGS_DECODE`` when a value does not
                fit its field.
        """
        ...

    @staticmethod
    def from_dict(value: Mapping[str, Any]) -> OpenAISettings:
        """Create settings from a mapping.

        Args:
            value: the same keys the constructor accepts; unknown keys are
                kept as extra fields.

        Returns:
            the decoded settings.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_SETTINGS_DECODE`` when a value does
                not fit its field.
        """
        ...

    def to_dict(self) -> JsonDict:
        """Return the set fields and extra fields as a dictionary."""
        ...

    def model_dump_json(self) -> str:
        """Return ``to_dict()`` as a JSON string."""
        ...

    def __repr__(self) -> str:
        """Return the class name with the settings JSON."""
        ...

class OpenAIResponsesSettings:
    """OpenAI Responses generation settings.

    Arguments, omission, and unknown keyword arguments behave as for
    ``OpenAISettings``.
    """

    def __init__(
        self,
        *,
        temperature: float | None = ...,
        top_p: float | None = ...,
        max_output_tokens: int | None = ...,
        reasoning: JsonDict | None = ...,
        store: bool | None = ...,
        include: list[str] | None = ...,
        metadata: Mapping[str, Any] | None = ...,
        **extra: Any,
    ) -> None:
        """Create OpenAI Responses settings.

        Args:
            temperature: sampling temperature.
            top_p: nucleus sampling probability.
            max_output_tokens: output-token cap, including reasoning tokens.
            reasoning: reasoning configuration, such as ``{"effort": "low"}``.
            store: whether OpenAI may store the response.
            include: additional output data to include in the response.
            metadata: request metadata object.
            **extra: other Responses fields, sent unchanged.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_SETTINGS_DECODE`` when a value does not
                fit its field.
        """
        ...

    @staticmethod
    def from_dict(value: Mapping[str, Any]) -> OpenAIResponsesSettings:
        """Create settings from a mapping, as ``OpenAISettings.from_dict()``.

        Args:
            value: the same keys the constructor accepts; unknown keys are
                kept as extra fields.

        Returns:
            the decoded settings.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_SETTINGS_DECODE`` when a value does
                not fit its field.
        """
        ...

    def to_dict(self) -> JsonDict:
        """Return the set fields and extra fields as a dictionary."""
        ...

    def model_dump_json(self) -> str:
        """Return ``to_dict()`` as a JSON string."""
        ...

    def __repr__(self) -> str:
        """Return the class name with the settings JSON."""
        ...

class AnthropicSettings:
    """Anthropic Messages generation settings.

    Arguments map to the same-named top-level request fields. Unknown keyword
    arguments are kept and sent as extra top-level fields. A prompt built
    without ``model_settings`` sends ``max_tokens`` 4096.
    """

    def __init__(
        self,
        *,
        max_tokens: int = ...,
        temperature: float | None = ...,
        top_p: float | None = ...,
        top_k: int | None = ...,
        stop_sequences: list[str] | None = ...,
        metadata: Mapping[str, Any] | None = ...,
        thinking: JsonDict | None = ...,
        **extra: Any,
    ) -> None:
        """Create Anthropic settings.

        Args:
            max_tokens: maximum output tokens.
            temperature: sampling temperature.
            top_p: nucleus sampling probability.
            top_k: top-k sampling limit.
            stop_sequences: custom stop sequences.
            metadata: request metadata object.
            thinking: extended thinking configuration, such as
                ``{"type": "enabled", "budget_tokens": 2048}``.
            **extra: other Messages fields, sent unchanged.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_SETTINGS_DECODE`` when a value does not
                fit its field.
        """
        ...

    @staticmethod
    def from_dict(value: Mapping[str, Any]) -> AnthropicSettings:
        """Create settings from a mapping, as ``OpenAISettings.from_dict()``.

        Args:
            value: the same keys the constructor accepts; unknown keys are
                kept as extra fields.

        Returns:
            the decoded settings.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_SETTINGS_DECODE`` when a value does
                not fit its field.
        """
        ...

    def to_dict(self) -> JsonDict:
        """Return the set fields and extra fields as a dictionary."""
        ...

    def model_dump_json(self) -> str:
        """Return ``to_dict()`` as a JSON string."""
        ...

    def __repr__(self) -> str:
        """Return the class name with the settings JSON."""
        ...

class GeminiSettings:
    """Gemini and Vertex GenerateContent settings.

    Sampling knobs such as ``temperature``, ``top_p``, ``top_k``,
    ``max_output_tokens``, and ``thinking_config`` go inside
    ``generation_config``. Omitted arguments are left out of the request.
    Unknown keyword arguments are kept and sent as extra top-level fields.
    """

    def __init__(
        self,
        *,
        generation_config: JsonDict | None = ...,
        safety_settings: list[JsonDict] | None = ...,
        cached_content: str | None = ...,
        labels: Mapping[str, Any] | None = ...,
        **extra: Any,
    ) -> None:
        """Create Gemini or Vertex settings.

        Args:
            generation_config: the native generation config object.
            safety_settings: the native safety settings, each with a
                ``category`` and ``threshold``.
            cached_content: the cached content resource name to reuse.
            labels: request labels object.
            **extra: other GenerateContent fields, sent unchanged.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_SETTINGS_DECODE`` when a value does not
                fit its field.
        """
        ...

    @staticmethod
    def from_dict(value: Mapping[str, Any]) -> GeminiSettings:
        """Create settings from a mapping, as ``OpenAISettings.from_dict()``.

        Args:
            value: the same keys the constructor accepts; unknown keys are
                kept as extra fields.

        Returns:
            the decoded settings.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_SETTINGS_DECODE`` when a value does
                not fit its field.
        """
        ...

    def to_dict(self) -> JsonDict:
        """Return the set fields and extra fields as a dictionary."""
        ...

    def model_dump_json(self) -> str:
        """Return ``to_dict()`` as a JSON string."""
        ...

    def __repr__(self) -> str:
        """Return the class name with the settings JSON."""
        ...

class Prompt:
    """A prompt held as one provider-native request plus its variables.

    Text variables are ``${name}`` or ``{{name}}`` placeholders, bound with
    ``bind()`` or at ``render()``. Media variables are ``${media:name}``
    placeholders, bound with ``bind_media()``. Builder methods such as
    ``user()`` and ``bind()`` return a new prompt; ``*_mut`` methods change
    this one.

    Attributes:
        provider: ``"openai"``, ``"anthropic"``, ``"google"``, ``"vertex"``,
            or a custom provider name. Gemini prompts report ``"google"``.
        request: the native request. Assigning a ``ProviderRequest`` or an
            equivalent dictionary replaces it and adopts its model.
        messages: as ``ProviderRequest.messages``.
        message: as ``ProviderRequest.message``.
        system_messages: as ``ProviderRequest.system``.
        model: the model name. Assigning also updates the request's model and
            raises ``WYRD_PROMPT_400_EMPTY_MODEL`` for a blank name.
        variables: the text variables still unbound.
        media_variables: the media placeholders still unbound.
        model_settings: a copy of the typed generation settings, or ``None``
            when the request carries none.

    Examples:
        >>> from wyrd import MediaRef, Prompt
        >>> prompt = Prompt("Hi {{name}}, see ${media:logo}", "gpt-4o", provider="openai")
        >>> assert prompt.variables == ["name"]
        >>> assert prompt.media_variables == ["logo"]
        >>> bound = prompt.bind("name", "Ada").bind_media(
        ...     "logo",
        ...     MediaRef.image_url("https://example.com/logo.png"),
        ... )
        >>> assert bound.variables == []
        >>> assert bound.media_variables == []
    """

    provider: str
    request: ProviderRequest
    messages: list[JsonDict]
    message: JsonDict | None
    system_messages: Any
    model: str
    variables: list[str]
    media_variables: list[str]
    model_settings: (
        OpenAISettings | OpenAIResponsesSettings | AnthropicSettings | GeminiSettings | None
    )

    @property
    def response_schema(self) -> JsonDict | None:
        """The declared structured-output JSON Schema, whatever the provider body shape.

        `None` when the prompt declares no JSON-schema response format.
        """
        ...

    @property
    def response_schema_name(self) -> str | None:
        """The declared structured-output schema name, when one was given."""
        ...

    def __init__(
        self,
        messages: Any,
        model: str,
        *,
        provider: str,
        system: str | None = ...,
        response_format: ResponseFormat | type | str | JsonDict | None = ...,
        output: dict[str, type] | type | JsonDict | ResponseFormat | None = ...,
        operation: str | None = ...,
        cache: str | Mapping[str, Any] | None = ...,
        model_settings: OpenAISettings
        | OpenAIResponsesSettings
        | AnthropicSettings
        | GeminiSettings
        | Mapping[str, Any]
        | None = ...,
    ) -> None:
        """Build a prompt for any provider from one call.

        Args:
            messages: the user turns. A string is one user message; a list or
                tuple adds one user message per item; any other value is one
                user message. A non-string item is a provider-native content
                part or list of parts, such as ``Prompt.image_url()`` returns.
                For a custom provider every item must be a string.
            model: the provider model name; must not be blank.
            provider: ``"openai"``, ``"anthropic"``, ``"google"`` (Gemini),
                or ``"vertex"``. Any other lowercase name builds an
                OpenAI-compatible Chat request for that custom provider.
            system: the system instruction. OpenAI Responses stores it as
                ``instructions``. Omitted, no system instruction is sent.
            response_format: a ``ResponseFormat``, or a JSON Schema object or
                Pydantic model class used as a schema named ``"response"``.
                ``"verdict"`` asks for Wyrd's Verdict, and
                ``{"kind": "verdict", "data": Model}`` adds a required custom
                ``data`` object, given as a JSON Schema or Pydantic model
                class; the Prompt keeps the name and Wyrd supplies the schema.
                Omitted, the provider's default text output applies.
            output: a structured-output declaration that replaces
                ``response_format`` when both are set. A Pydantic model class
                becomes a schema named after the class and is kept for decoding
                results; a dictionary with a ``type``, ``properties``, or
                ``$schema`` key is a raw JSON Schema; any other dictionary maps
                required field names to Python types. Object schemas default to
                ``additionalProperties: false``.
            operation: with OpenAI, ``"responses"`` builds an OpenAI Responses
                request instead of Chat. Ignored otherwise.
            cache: OpenAI Chat only: the ``prompt_cache_key``, given as a
                string or as a mapping with a ``prompt_cache_key`` or ``key``
                item. A ``prompt_cache_key`` in ``model_settings`` wins.
                Ignored for other providers.
            model_settings: generation settings for this provider, as the
                matching settings class or a mapping of its fields. Omitted,
                provider defaults apply (Anthropic sends ``max_tokens`` 4096).

        Raises:
            WyrdError: ``WYRD_PROMPT_400_EMPTY_MODEL`` for a blank model;
                ``WYRD_PROMPT_400_INVALID_RESPONSE_SCHEMA`` for a schema that
                is not a JSON object; ``WYRD_PROMPT_400_INVALID`` for an
                unsupported ``output`` value;
                ``WYRD_PROMPT_400_SETTINGS_PROVIDER_MISMATCH`` for settings of
                another provider; ``WYRD_PROMPT_400_SETTINGS_DECODE`` for a
                settings mapping that does not decode;
                ``WYRD_PROMPT_400_MEDIA_IN_SYSTEM_MESSAGE`` for a media
                placeholder in the system instruction.
        """
        ...

    @staticmethod
    def openai_chat(
        model: str,
        *,
        system: str | None = ...,
        messages: Any | None = ...,
        response_format: ResponseFormat | type | str | JsonDict | None = ...,
        output: dict[str, type] | type | JsonDict | ResponseFormat | None = ...,
        cache: str | Mapping[str, Any] | None = ...,
        model_settings: OpenAISettings | Mapping[str, Any] | None = ...,
    ) -> Prompt:
        """Build an OpenAI Chat Completions prompt.

        ``system`` becomes the first message.

        Args:
            model: the provider model name; must not be blank.
            system: the system instruction. Omitted, none is sent.
            messages: a string or an iterable of strings, each one user
                message. Omitted, no user message is added.
            response_format: as for ``Prompt()``.
            output: as for ``Prompt()``.
            cache: as for ``Prompt()``.
            model_settings: ``OpenAISettings``, or a mapping of its fields.

        Returns:
            the new prompt.

        Raises:
            WyrdError: as for ``Prompt()``.
        """
        ...

    @staticmethod
    def openai_responses(
        model: str,
        *,
        instructions: str | None = ...,
        messages: Any | None = ...,
        response_format: ResponseFormat | type | str | JsonDict | None = ...,
        output: dict[str, type] | type | JsonDict | ResponseFormat | None = ...,
        model_settings: OpenAIResponsesSettings | Mapping[str, Any] | None = ...,
    ) -> Prompt:
        """Build an OpenAI Responses prompt.

        Each message becomes a user input item.

        Args:
            model: the provider model name; must not be blank.
            instructions: the Responses system text. Omitted, none is sent.
            messages: a string or an iterable of strings, each one user
                message. Omitted, no user message is added.
            response_format: as for ``Prompt()``.
            output: as for ``Prompt()``.
            model_settings: ``OpenAIResponsesSettings``, or a mapping of its fields.

        Returns:
            the new prompt.

        Raises:
            WyrdError: as for ``Prompt()``.
        """
        ...

    @staticmethod
    def anthropic(
        model: str,
        *,
        system: str | None = ...,
        messages: Any | None = ...,
        response_format: ResponseFormat | type | str | JsonDict | None = ...,
        output: dict[str, type] | type | JsonDict | ResponseFormat | None = ...,
        model_settings: AnthropicSettings | Mapping[str, Any] | None = ...,
    ) -> Prompt:
        """Build an Anthropic Messages prompt.

        ``system`` becomes the request's ``system`` field.

        Args:
            model: the provider model name; must not be blank.
            system: the system instruction. Omitted, none is sent.
            messages: a string or an iterable of strings, each one user
                message. Omitted, no user message is added.
            response_format: as for ``Prompt()``.
            output: as for ``Prompt()``.
            model_settings: ``AnthropicSettings``, or a mapping of its fields.

        Returns:
            the new prompt.

        Raises:
            WyrdError: as for ``Prompt()``.
        """
        ...

    @staticmethod
    def gemini(
        model: str,
        *,
        system: str | None = ...,
        messages: Any | None = ...,
        response_format: ResponseFormat | type | str | JsonDict | None = ...,
        output: dict[str, type] | type | JsonDict | ResponseFormat | None = ...,
        model_settings: GeminiSettings | Mapping[str, Any] | None = ...,
    ) -> Prompt:
        """Build a Gemini GenerateContent prompt.

        ``system`` becomes ``system_instruction``.

        Args:
            model: the provider model name; must not be blank.
            system: the system instruction. Omitted, none is sent.
            messages: a string or an iterable of strings, each one user
                message. Omitted, no user message is added.
            response_format: as for ``Prompt()``.
            output: as for ``Prompt()``.
            model_settings: ``GeminiSettings``, or a mapping of its fields.

        Returns:
            the new prompt.

        Raises:
            WyrdError: as for ``Prompt()``.
        """
        ...

    @staticmethod
    def vertex(
        model: str,
        *,
        system: str | None = ...,
        messages: Any | None = ...,
        response_format: ResponseFormat | type | str | JsonDict | None = ...,
        output: dict[str, type] | type | JsonDict | ResponseFormat | None = ...,
        model_settings: GeminiSettings | Mapping[str, Any] | None = ...,
    ) -> Prompt:
        """Build a Vertex GenerateContent prompt.

        ``system`` becomes ``system_instruction``, as for ``Prompt.gemini()``.

        Args:
            model: the provider model name; must not be blank.
            system: the system instruction. Omitted, none is sent.
            messages: a string or an iterable of strings, each one user
                message. Omitted, no user message is added.
            response_format: as for ``Prompt()``.
            output: as for ``Prompt()``.
            model_settings: ``GeminiSettings``, or a mapping of its fields.

        Returns:
            the new prompt.

        Raises:
            WyrdError: as for ``Prompt()``.
        """
        ...

    @staticmethod
    def jev(
        model: str,
        *,
        state: str,
        questions: Mapping[str, Any],
    ) -> Prompt:
        """Build a TypeSafe Jev ``system_one`` decision prompt.

        Each question is a ``wyrd.prompt.decisions`` model, lowered to its
        native Jev question (Noul criteria become ``{"true", "false"}``), or
        a native Jev question mapping kept as authored; one map may mix both.
        An Agent check reads the answers through its ``verdict_transform``.

        Args:
            model: the Jev model, such as ``jev-latest``; must not be blank.
            state: the text the questions are about, usually a ``${name}``
                placeholder bound per call.
            questions: question key to question; each answer returns under
                its key.

        Returns:
            the new prompt.

        Raises:
            WyrdError: ``WYRD_SPEC_400_VALIDATION`` naming ``questions.<key>``
                for a question in neither form, or the builder's error for a
                blank model or a broken Jev bound, such as no questions.
        """
        ...

    @staticmethod
    def gemini_decisions(
        model: str,
        *,
        input: str | Mapping[str, Any] | Sequence[Mapping[str, Any]],
        questions: Mapping[str, Any],
    ) -> Prompt:
        """Build a Google Gemini Decisions prompt.

        Each question is a ``wyrd.prompt.decisions`` model, lowered to its
        native Decisions question (Noul criteria become
        ``{"true_description", "false_description"}``), or a native Decisions
        question mapping kept as authored; one map may mix both. An Agent
        check reads the answers through its ``verdict_transform``.

        Args:
            model: the Decisions model, such as ``gemini-decision-1``; must
                not be blank.
            input: what the questions are about: text, usually holding a
                ``${name}`` placeholder bound per call, or a native Decisions
                content block or list of blocks; a ``${media:name}``
                placeholder binds media as a native block.
            questions: question key to question; each answer returns under
                its key.

        Returns:
            the new prompt.

        Raises:
            WyrdError: ``WYRD_SPEC_400_VALIDATION`` naming ``input`` or
                ``questions.<key>`` for a value in no native form, or the
                builder's error for a blank model or a broken Decisions
                bound, such as an empty input or a malformed question key.
        """
        ...

    def system(self, text: str) -> Prompt:
        """Return a copy with a system instruction.

        OpenAI Chat inserts a new first system message; the other providers
        replace their system field (``instructions`` for OpenAI Responses).

        Args:
            text: the system instruction text.

        Returns:
            the new prompt.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_PROVIDER_MISMATCH`` for a non-chat prompt such as Jev,
                or ``WYRD_PROMPT_400_MEDIA_IN_SYSTEM_MESSAGE`` when ``text``
                holds a media placeholder.
        """
        ...

    def user(self, content: Any) -> Prompt:
        """Return a copy with one user message appended.

        Args:
            content: a string, or a provider-native content part or list of
                parts, such as ``Prompt.image_url()`` returns.

        Returns:
            the new prompt.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_PROVIDER_MISMATCH`` for a non-chat prompt such as Jev.
        """
        ...

    def assistant(self, content: Any) -> Prompt:
        """Return a copy with one assistant (Gemini: ``model``) message appended.

        Args:
            content: a string, or a provider-native content part or list of
                parts, as for ``Prompt.user()``.

        Returns:
            the new prompt.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_PROVIDER_MISMATCH`` for a non-chat prompt such as Jev.
        """
        ...

    def tool_result(self, tool_use_id: str, content: str, is_error: bool = ...) -> Prompt:
        """Return a copy with a tool result appended in the provider's native form.

        Args:
            tool_use_id: the tool call being answered: the call id for OpenAI
                and Anthropic, the function name for Gemini and Vertex.
            content: the tool output text.
            is_error: mark the result as an error. Only Anthropic sends it.
                Defaults to ``False``.

        Returns:
            the new prompt.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_PROVIDER_MISMATCH`` for a non-chat prompt such as Jev.
        """
        ...

    def render(self, **kwargs: str) -> ProviderRequest:
        """Substitute text variables and return the provider request.

        The prompt itself is unchanged. Values are inserted as JSON string
        content, so they cannot add fields to the request.

        Args:
            **kwargs: a value for every name in ``variables``; non-string
                values are converted with ``str()``.

        Returns:
            the rendered provider request.

        Raises:
            WyrdError: ``WYRD_PROMPT_422_MISSING_VARIABLE`` when a declared
                variable has no value, or
                ``WYRD_PROMPT_422_MISSING_MEDIA_VARIABLE`` when a media
                placeholder is still unbound.
        """
        ...

    def bind(self, name: str | None = ..., value: Any | None = ..., **kwargs: Any) -> Prompt:
        """Return a copy with some text variables substituted.

        Unlike ``render()``, binding a subset is allowed; bound names leave
        ``variables``.

        Args:
            name: one variable name, used together with ``value``.
            value: the value for ``name``, converted with ``str()``.
            **kwargs: more variable values, converted with ``str()``.

        Returns:
            the new prompt.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_INVALID`` when no binding is
                given.
        """
        ...

    def bind_mut(self, name: str | None = ..., value: Any | None = ..., **kwargs: Any) -> None:
        """Substitute some text variables in this prompt in place, as ``Prompt.bind()``.

        Args:
            name: one variable name, used together with ``value``.
            value: the value for ``name``, converted with ``str()``.
            **kwargs: more variable values, converted with ``str()``.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_INVALID`` when no binding is
                given.
        """
        ...

    def bind_media(self, name: str, media: MediaRef) -> Prompt:
        """Return a copy with a media placeholder replaced by native media content.

        Args:
            name: the placeholder name, without the ``${media:...}`` wrapper.
            media: the media to insert.

        Returns:
            the new prompt.

        Raises:
            WyrdError: ``WYRD_PROMPT_422_UNDECLARED_MEDIA_PLACEHOLDER`` when
                no ``${media:name}`` part exists;
                ``WYRD_PROMPT_422_MEDIA_PLACEHOLDER_NOT_ISOLATED`` when the
                placeholder shares its text part;
                ``WYRD_PROMPT_400_UNSUPPORTED_MEDIA_FOR_PROVIDER`` for a
                combination the provider rejects (see ``MediaRef``);
                ``WYRD_PROMPT_400_INVALID_MEDIA_TYPE`` for a missing or empty
                MIME type the provider needs.
        """
        ...

    def bind_media_mut(self, name: str, media: MediaRef) -> None:
        """Replace a media placeholder in this prompt in place, as ``Prompt.bind_media()``.

        Args:
            name: the placeholder name, without the ``${media:...}`` wrapper.
            media: the media to insert.

        Raises:
            WyrdError: as for ``Prompt.bind_media()``.
        """
        ...

    def model_dump(self) -> JsonDict:
        """Return the prompt in its authored portable or native form as a dictionary."""
        ...

    def model_dump_json(self) -> str:
        """Return the prompt in its authored portable or native form as a JSON string."""
        ...

    @staticmethod
    def model_validate_json(data: str) -> Prompt:
        """Rebuild a prompt from ``model_dump_json()`` output.

        Args:
            data: the JSON text.

        Returns:
            the rebuilt prompt.

        Raises:
            WyrdError: when ``data`` is not a valid portable or native prompt.
        """
        ...

    @staticmethod
    def load(path: PathLike) -> Prompt:
        """Load a prompt from a Prompt Card ``spec`` body file.

        Both the stored native form and the declarative authoring form (a
        ``provider`` key instead of ``request``) are accepted.

        Args:
            path: a ``.json``, ``.yaml``, or ``.yml`` file.

        Returns:
            the loaded prompt.

        Raises:
            WyrdError: ``WYRD_PROMPT_500_LOADER_IO`` when the file cannot be
                read, ``WYRD_PROMPT_400_LOADER_BAD_EXTENSION`` for another
                extension, or a validation error for invalid content.
        """
        ...

    def dump(self, path: PathLike) -> None:
        """Write this prompt as a Prompt Card ``spec`` body file.

        Args:
            path: a ``.json``, ``.yaml``, or ``.yml`` file, written in that
                format.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_LOADER_BAD_EXTENSION``,
                ``WYRD_PROMPT_500_LOADER_IO``, or a validation error when the
                prompt is not a valid Prompt Card body.
        """
        ...

    @staticmethod
    def openai_image_url(url: str, detail: str | None = ...) -> JsonDict:
        """Return an OpenAI Chat ``image_url`` content part.

        Args:
            url: the image URL or ``data:`` URL.
            detail: ``"low"``, ``"high"``, or ``"auto"``. Omitted, OpenAI
                chooses.


        Returns:
            the content part.
        """
        ...

    @staticmethod
    def openai_audio(data: str, format: str) -> JsonDict:
        """Return an OpenAI Chat ``input_audio`` content part.

        Args:
            data: the base64 audio payload.
            format: the audio format, such as ``"wav"`` or ``"mp3"``.


        Returns:
            the content part.
        """
        ...

    @staticmethod
    def openai_file_data(file_data: str, filename: str | None = None) -> JsonDict:
        """Return an OpenAI Chat inline ``file`` content part.

        Args:
            file_data: the base64 file payload or ``data:`` URL.
            filename: the file name. Omitted, none is sent.


        Returns:
            the content part.
        """
        ...

    @staticmethod
    def openai_file_id(file_id: str) -> JsonDict:
        """Return an OpenAI Chat ``file`` content part for an uploaded file id.

        Args:
            file_id: the uploaded file id.

        Returns:
            the content part.
        """
        ...

    @staticmethod
    def anthropic_image_url(url: str) -> JsonDict:
        """Return an Anthropic URL-sourced ``image`` content block.

        Args:
            url: the image URL.

        Returns:
            the content block.
        """
        ...

    @staticmethod
    def anthropic_image_file_id(file_id: str) -> JsonDict:
        """Return an Anthropic ``image`` content block for an uploaded file id.

        Args:
            file_id: the uploaded file id.

        Returns:
            the content block.
        """
        ...

    @staticmethod
    def anthropic_document_text(media_type: str, data: str, title: str | None = None) -> JsonDict:
        """Return an Anthropic plain-text ``document`` block, as ``Prompt.document_text()``.

        Args:
            media_type: the document MIME type, such as ``text/plain``.
            data: the document text.
            title: the document title. Omitted, none is sent.

        Returns:
            the content block.
        """
        ...

    @staticmethod
    def anthropic_document_file_id(file_id: str, title: str | None = None) -> JsonDict:
        """Return an Anthropic ``document`` block for an uploaded file id.

        Args:
            file_id: the uploaded file id.
            title: the document title. Omitted, none is sent.


        Returns:
            the content block.
        """
        ...

    @staticmethod
    def google_inline_data(mime_type: str, data: str) -> JsonDict:
        """Return a Gemini or Vertex ``inline_data`` part.

        Args:
            mime_type: the payload MIME type.
            data: the base64 payload.


        Returns:
            the part.
        """
        ...

    @staticmethod
    def anthropic_image_base64(media_type: str, data: str) -> JsonDict:
        """Return an Anthropic base64 ``image`` content block.

        Args:
            media_type: the image MIME type, such as ``image/png``.
            data: the base64 image payload.


        Returns:
            the content block.
        """
        ...

    @staticmethod
    def google_file_data(mime_type: str, file_uri: str) -> JsonDict:
        """Return a Gemini or Vertex ``file_data`` part.

        Args:
            mime_type: the file MIME type.
            file_uri: a ``gs://`` or Gemini file API URI.


        Returns:
            the part.
        """
        ...

    @staticmethod
    def image_url(url: str, *, detail: str | None = ..., provider: str = ...) -> JsonDict:
        """Return an image-URL content value for OpenAI Chat or Anthropic.

        Args:
            url: the image URL.
            detail: the OpenAI detail level; Anthropic ignores it.
            provider: ``"openai"`` (the default) or ``"anthropic"``.

        Returns:
            the provider-native content value.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_PROVIDER_MISMATCH`` for any other
                provider.
        """
        ...

    @staticmethod
    def image_base64(media_type: str, data: str) -> JsonDict:
        """Return an Anthropic base64 ``image`` block, as ``Prompt.anthropic_image_base64()``.

        Args:
            media_type: the image MIME type, such as ``image/png``.
            data: the base64 image payload.

        Returns:
            the content block.
        """
        ...

    @staticmethod
    def file_uri(mime_type: str, file_uri: str) -> JsonDict:
        """Return a Gemini or Vertex ``file_data`` part, as ``Prompt.google_file_data()``.

        Args:
            mime_type: the file MIME type.
            file_uri: a ``gs://`` or Gemini file API URI.

        Returns:
            the part.
        """
        ...

    @staticmethod
    def file_id(file_id: str) -> JsonDict:
        """Return an OpenAI Chat ``file`` content part for an uploaded file id.

        Args:
            file_id: the uploaded file id.

        Returns:
            the content part.
        """
        ...

    @staticmethod
    def document_text(media_type: str, data: str, title: str | None = ...) -> JsonDict:
        """Return an Anthropic plain-text ``document`` block.

        Args:
            media_type: the document MIME type, such as ``text/plain``.
            data: the document text.
            title: the document title. Omitted, none is sent.


        Returns:
            the content block.
        """
        ...

    def __str__(self) -> str:
        """Return the native prompt as pretty-printed JSON."""
        ...

class PromptReference:
    """An Agent's prompt slot: a declared Prompt Card or an inline ``Prompt``.

    Attributes:
        kind: ``"card"`` or ``"inline"`` for references built here;
            ``"sibling"`` or ``"path"`` for ones loaded from JSON.
        card_ref: the Prompt Card reference when ``kind`` is ``"card"``,
            otherwise ``None``.
        prompt: a copy of the inline prompt when ``kind`` is ``"inline"``,
            otherwise ``None``.
    """

    kind: str
    card_ref: CardRef | None
    prompt: Prompt | None

    @staticmethod
    def card(name: str, version: str, *, uid: str | None = ...) -> PromptReference:
        """Reference a declared Prompt Card.

        Args:
            name: the card name.
            version: the card version or version requirement, such as
                ``"1.2.3"``.
            uid: the exact card UID. Omitted, the reference is resolved by
                name and version.

        Returns:
            the Prompt Card reference.

        Raises:
            WyrdError: ``WYRD_SPEC_400_VALIDATION`` when a field is invalid.
        """
        ...

    @staticmethod
    def inline(prompt: Prompt) -> PromptReference:
        """Embed a copy of ``prompt``.

        Args:
            prompt: the prompt to copy.

        Returns:
            the inline reference.

        Raises:
            WyrdError: ``WYRD_DATA_400_VALIDATION`` when ``prompt`` is not a
                ``Prompt``.
        """
        ...

    def model_dump(self) -> JsonDict:
        """Return this reference as a dictionary."""
        ...

    def model_dump_json(self) -> str:
        """Return this reference as a JSON string."""
        ...

    @staticmethod
    def model_validate_json(data: str) -> PromptReference:
        """Rebuild a reference from ``model_dump_json()`` output.

        Args:
            data: the JSON text.

        Returns:
            the rebuilt reference.

        Raises:
            WyrdError: when ``data`` is not a valid prompt reference.
        """
        ...

class PromptCardMetadata:
    """The prompt a ``PromptCard`` stores as its ``spec`` body.

    The stored prompt is read back through ``to_dict()`` or ``to_spec()``; the
    object exposes no ``prompt`` attribute."""

    def __init__(
        self,
        prompt: Prompt | None = ...,
        *,
        model_settings: OpenAISettings
        | OpenAIResponsesSettings
        | AnthropicSettings
        | GeminiSettings
        | Mapping[str, Any]
        | None = ...,
    ) -> None:
        """Wrap a prompt as card metadata.

        Args:
            prompt: the prompt to store. Omitted, a raw placeholder prompt is
                stored for the caller to replace.
            model_settings: settings applied to ``prompt`` first, as for
                ``PromptCard()``. Omitted, the prompt's settings are kept.

        Raises:
            WyrdError: ``WYRD_DATA_400_VALIDATION`` when ``prompt`` is not a
                ``Prompt``; ``WYRD_PROMPT_400_SETTINGS_PROVIDER_MISMATCH`` or
                ``WYRD_PROMPT_400_SETTINGS_DECODE`` for unusable settings.
        """
        ...

    def to_dict(self) -> JsonDict:
        """Return this metadata as a dictionary."""
        ...

    def to_spec(self) -> JsonDict:
        """Return the validated Prompt Card ``spec`` body as a dictionary.

        Raises:
            WyrdError: when the stored prompt fails Prompt Card validation.
        """
        ...

class PromptCard:
    """A local Prompt Card: a ``Prompt`` plus card identity, labels, and annotations.

    It saves and loads card envelopes as local files; declaration belongs to
    the client. Identity fields are validated when the card is serialized or
    turned into a ``CardRef``, not when they are assigned.

    Attributes:
        name, version, uid: the card identity; assignable.
        labels: queryable user labels; assignable.
        annotations: free-form user annotations; assignable.
        metadata: the stored ``PromptCardMetadata``; assigning it replaces the
            prompt.
        prompt: the card's prompt; assigning it replaces the stored prompt.
        model_settings: a copy of the prompt's typed settings, or ``None``
            when the request carries none.
        ref: the card's exact ``CardRef``, carrying its declared version
            and UID; the value ``as_card_ref()`` returns.
        content_hash: the hash of the validated ``spec`` body.
        parameters: the text variables the prompt declares.
        is_fully_bound: ``True`` when the prompt declares no text variables.
    """

    name: str
    version: str
    uid: str
    labels: dict[str, str]
    annotations: dict[str, str]
    metadata: PromptCardMetadata
    prompt: Prompt
    model_settings: (
        OpenAISettings | OpenAIResponsesSettings | AnthropicSettings | GeminiSettings | None
    )
    @property
    def ref(self) -> CardRef:
        """Return this card's exact identity, as ``as_card_ref()`` does."""
        ...
    content_hash: str
    parameters: list[str]
    is_fully_bound: bool

    def __init__(
        self,
        prompt: Prompt,
        name: str | None = ...,
        version: str | None = ...,
        uid: str | None = ...,
        labels: Mapping[str, str] | None = ...,
        annotations: Mapping[str, str] | None = ...,
        metadata: PromptCardMetadata | None = ...,
        model_settings: OpenAISettings
        | OpenAIResponsesSettings
        | AnthropicSettings
        | GeminiSettings
        | Mapping[str, Any]
        | None = ...,
    ) -> None:
        """Create a local Prompt Card around ``prompt``.

        Args:
            prompt: the prompt to store.
            name: the card name. Omitted, ``"prompt"``.
            version: the card version. Omitted, ``"0.1.0"``.
            uid: the card UID. Omitted, a new UUIDv7.
            labels: queryable user labels, merged with any repository config
                defaults.
            annotations: free-form user annotations, merged with any
                repository config defaults.
            metadata: existing card metadata. Its prompt is always replaced
                by ``prompt``.
            model_settings: settings applied to ``prompt`` before storing,
                as the settings class for the prompt's provider or a mapping
                decoded for it. Omitted, the prompt's settings are kept.

        Raises:
            WyrdError: ``WYRD_DATA_400_VALIDATION`` when ``prompt`` is not a
                ``Prompt`` or a label or annotation is invalid;
                ``WYRD_PROMPT_400_SETTINGS_PROVIDER_MISMATCH`` or
                ``WYRD_PROMPT_400_SETTINGS_DECODE`` for unusable settings.
        """
        ...

    def save(self, path: PathLike) -> None:
        """Write this card's ``wyrd/v1`` envelope to a local file.

        Args:
            path: a ``.json``, ``.yaml``, or ``.yml`` file, written in that
                format.

        Raises:
            WyrdError: ``WYRD_PROMPT_400_LOADER_BAD_EXTENSION`` for another
                extension, a validation error for invalid identity or prompt,
                or ``WYRD_PROMPT_500_LOADER_IO`` when the file or its parent
                directories cannot be written.
        """
        ...

    @staticmethod
    def load(path: PathLike) -> PromptCard:
        """Load a card envelope from a local file, as ``PromptCard.from_path()``.

        Args:
            path: a ``.json``, ``.yaml``, or ``.yml`` file.

        Returns:
            the loaded card.

        Raises:
            WyrdError: as for ``PromptCard.from_path()``.
        """
        ...

    @staticmethod
    def from_path(path: PathLike) -> PromptCard:
        """Load a card envelope from a local ``.json``, ``.yaml``, or ``.yml`` file.

        Both the stored native ``spec`` and the declarative authoring ``spec``
        (a ``provider`` key instead of ``request``) are accepted.

        Args:
            path: a ``.json``, ``.yaml``, or ``.yml`` file.

        Returns:
            the loaded card.

        Raises:
            WyrdError: when the file cannot be read or parsed, or is not a
                ``wyrd/v1`` Prompt envelope with a uid and version.
        """
        ...

    def model_dump(self) -> JsonDict:
        """Return this card's ``wyrd/v1`` envelope as a dictionary.

        Raises:
            WyrdError: ``WYRD_SPEC_400_VALIDATION`` for invalid identity, or a
                prompt validation error.
        """
        ...

    def model_dump_json(self) -> str:
        """Return this card's ``wyrd/v1`` envelope as a JSON string.

        Raises:
            WyrdError: ``WYRD_SPEC_400_VALIDATION`` for invalid identity, or a
                prompt validation error.
        """
        ...

    def _to_card_envelope_json(self) -> str:
        """Return the registry adapter's single envelope conversion."""
        ...

    def as_card_ref(self) -> CardRef:
        """Return a ``CardRef`` of kind ``Prompt`` for this card's identity.

        Raises:
            WyrdError: ``WYRD_SPEC_400_VALIDATION`` when an identity field is
                invalid.
        """
        ...

    @staticmethod
    def model_validate_json(json_string: str) -> PromptCard:
        """Rebuild a card from ``model_dump_json()`` output.

        Args:
            json_string: the JSON envelope text.

        Returns:
            the rebuilt card.

        Raises:
            WyrdError: when the JSON is invalid or is not a ``wyrd/v1``
                Prompt envelope with a uid and version.
        """
        ...

    def __str__(self) -> str:
        """Return the envelope as pretty-printed JSON, or a short error string if invalid."""
        ...

__all__ = [
    "AnthropicSettings",
    "GeminiSettings",
    "MediaRef",
    "OpenAIResponsesSettings",
    "OpenAISettings",
    "Prompt",
    "PromptCard",
    "PromptCardMetadata",
    "PromptReference",
    "ProviderRequest",
    "ProviderResponse",
    "ResponseFormat",
    "WyrdError",
]
