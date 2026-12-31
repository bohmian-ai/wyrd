"""A Prompt dumped to YAML or JSON loads back unchanged."""

import json
from pathlib import Path

import pytest
from wyrd.prompt import Prompt, WyrdError


@pytest.mark.parametrize("suffix", ["yaml", "json"])
@pytest.mark.parametrize(
    "prompt",
    [
        pytest.param(
            Prompt.openai_chat(
                "gpt-4o",
                system="System {{tone}}",
                messages="Hello {{name}}",
                model_settings={"seed": 7},
            ),
            id="openai",
        ),
        pytest.param(
            Prompt.openai_responses(
                "gpt-4.1",
                instructions="System {{tone}}",
                messages="Hello {{name}}",
                model_settings={"reasoning": {"effort": "medium"}},
            ),
            id="openai-responses",
        ),
        pytest.param(
            Prompt.anthropic(
                "claude-sonnet-4",
                system="System {{tone}}",
                messages="Hello {{name}}",
                model_settings={"max_tokens": 256},
            ),
            id="anthropic",
        ),
        pytest.param(
            Prompt.gemini(
                "gemini-2.5-pro",
                system="System {{tone}}",
                messages="Hello {{name}}",
                model_settings={"generation_config": {"temperature": 0.2}},
            ),
            id="gemini",
        ),
        pytest.param(
            Prompt.vertex(
                "gemini-2.5-pro",
                system="System {{tone}}",
                messages="Hello {{name}}",
                model_settings={"generation_config": {"max_output_tokens": 64}},
            ),
            id="vertex",
        ),
    ],
)
def test_dumped_prompt_loads_back_unchanged(tmp_path: Path, prompt: Prompt, suffix: str) -> None:
    path = tmp_path / f"prompt.{suffix}"
    prompt.dump(path)

    assert Prompt.load(path).model_dump() == prompt.model_dump()


def test_native_prompt_load_preserves_extension_options(tmp_path: Path) -> None:
    path = tmp_path / "native.json"
    authored = {
        "provider": "openai",
        "model": "gpt-4o",
        "format": "chat_completion",
        "body": {"messages": [{"role": "user", "content": "hi"}], "future": True},
    }
    Prompt.model_validate_json(json.dumps(authored)).dump(path)

    assert Prompt.load(path).model_dump() == authored


def test_responses_namespace_keeps_its_functions_and_call_identity(tmp_path: Path) -> None:
    path = tmp_path / "namespaces.json"
    lookup = {
        "type": "function",
        "name": "lookup",
        "parameters": {"type": "object", "properties": {"id": {"type": "string"}}},
    }
    call = {"type": "function_call", "call_id": "c1", "name": "lookup", "arguments": "{}"}
    authored = {
        "provider": "openai",
        "model": "gpt-5.4",
        "format": "responses",
        "body": {
            "input": [call, {**call, "call_id": "c2", "namespace": "crm"}],
            "tools": [
                lookup,
                {
                    "type": "namespace",
                    "name": "crm",
                    "description": "Customer records.",
                    "tools": [lookup, {"type": "function", "name": "update"}],
                },
            ],
        },
    }
    Prompt.model_validate_json(json.dumps(authored)).dump(path)

    prompt = Prompt.load(path)
    request = prompt.request.openai_responses()
    ordinary, namespace = request.tools

    assert prompt.model_dump() == authored
    assert (ordinary.kind, ordinary.as_function_name()) == ("function", "lookup")
    assert (namespace.kind, namespace.as_namespace_name()) == ("namespace", "crm")
    assert namespace.as_namespace_function_names() == ["lookup", "update"]
    assert [item.as_function_call_namespace() for item in request.input] == [None, "crm"]
    with pytest.raises(WyrdError) as mismatch:
        namespace.as_function_name()
    assert mismatch.value.code == "WYRD_PROMPT_400_PROVIDER_MISMATCH"
    chat = Prompt.openai_chat("gpt-4o", messages="hi").request
    with pytest.raises(WyrdError) as other_format:
        chat.openai_responses()
    assert other_format.value.code == "WYRD_PROMPT_400_PROVIDER_MISMATCH"


def test_missing_prompt_file_is_refused(tmp_path: Path) -> None:
    with pytest.raises(WyrdError) as error:
        Prompt.load(tmp_path / "missing.yaml")

    assert error.value.code == "WYRD_PROMPT_500_LOADER_IO"


@pytest.mark.parametrize("name", ["prompt.txt", "prompt"])
def test_prompt_file_without_a_yaml_or_json_extension_is_refused(tmp_path: Path, name: str) -> None:
    path = tmp_path / name
    path.touch()

    with pytest.raises(WyrdError) as error:
        Prompt.load(path)

    assert error.value.code == "WYRD_PROMPT_400_LOADER_BAD_EXTENSION"
