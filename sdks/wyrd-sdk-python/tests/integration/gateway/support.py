"""Deployment setup and evidence readers for gateway journeys.

Journeys point a real ``WyrdTestServer`` at the shared ``tests.upstream``
provider mock, drive unmodified clients through the server, and read the
published ``bifrost.gateway.calls`` rows once.
"""

from __future__ import annotations

import base64
import json
from typing import Any, Literal

import openai
from wyrd.bifrost import Bifrost
from wyrd.gateway_admin import Gateway, ProviderAdapter, ProviderAuth, ProviderDeployment
from wyrd.testing import WyrdTestServer, cli

from ...upstream import Receiver
from ..support import client_of

PROVIDER_KEY = "sk-native-upstream"

BINDINGS = {
    "openai": "test-provider-key",
    "anthropic": "test-anthropic-key",
    "gemini": "test-gemini-key",
    "vertex": "test-vertex-key",
}

BUILTIN_IDENTITIES = ("deepseek", "grok", "mistral", "meta")
"""Suppliers whose credentials name them as ``builtin:<name>``."""


def deploy(
    server: WyrdTestServer,
    provider: Literal[
        "openai", "anthropic", "gemini", "vertex", "deepseek", "grok", "mistral", "meta"
    ],
    adapter: ProviderAdapter | None = None,
    *,
    name: str | None = None,
    access: Literal["open", "granted"] = "open",
    models: list[str] | None = None,
    secret: str | None = None,
) -> None:
    """Store a provider's credential and its deployment named ``name``.

    ``name`` defaults to ``provider``; callers then address any model as
    ``<name>/<model>``. A ``"granted"`` deployment needs a deployment- or
    model-scoped grant. ``models`` limits the deployment to those models, which
    ``/v1/models`` then lists.

    The credential goes through in-process ``wyrd gateway credential put`` and
    the deployment through the public Python ``Gateway``, both as the harness
    admin. It is the managed ``secret`` when one is given, so deployments can
    pay with distinct keys, and otherwise reads the operator binding the test
    server assigns to ``provider``. DeepSeek, Grok, Mistral and Meta have no such
    binding, so each needs a ``secret``, and its credential carries the identity
    reserved for the built-in.
    """
    gateway = Gateway(client_of(server))
    name = name or provider
    credential = f"{name}-key"
    cli.put_provider_credential(
        {
            "name": credential,
            "provider": f"builtin:{provider}" if provider in BUILTIN_IDENTITIES else provider,
            "source": {"managed_secret": {"secret": secret}}
            if secret
            else {"environment": {"binding": BINDINGS[provider]}},
        },
        client=client_of(server),
    )
    header = {"anthropic": "x-api-key", "gemini": "x-goog-api-key"}.get(provider)
    auth: ProviderAuth = (
        {"api_key_header": {"header": header, "credential": credential}}
        if header
        else {"bearer": {"credential": credential}}
    )
    if adapter is None:
        assert provider != "vertex", "a Vertex deployment needs its project and location adapter"
        adapter = provider
    deployment: ProviderDeployment = {
        "name": name,
        "adapter": adapter,
        "auth": auth,
        "access": access,
    }
    if models is not None:
        deployment["models"] = models
    gateway.put_deployment(deployment)


def access_token(server: WyrdTestServer, api_key: str) -> str:
    """A Wyrd access token for ``api_key``, from the public client the way a third-party caller gets one."""
    return client_of(server, api_key).access_token()


def capabilities(client: openai.OpenAI, token: str, **query: str | int) -> dict[str, Any]:
    """One page of ``GET /v1/gateway/capabilities``, read by a stock OpenAI client.

    The page is a Wyrd API read, so ``token`` travels as the Wyrd access token
    beside the client's own ``Authorization`` header.
    """
    page = client.get(
        "/gateway/capabilities",
        cast_to=object,
        options={"headers": {"X-Wyrd-Access-Token": f"Bearer {token}"}, "params": query},
    )
    assert isinstance(page, dict)
    return page


def subject(token: str) -> str:
    """The principal id a Wyrd access token identifies, from its unverified claims."""
    payload = token.split(".")[1]
    return json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))["sub"]


def calls(server: WyrdTestServer, where: str, columns: str) -> list[dict[str, Any]]:
    """Publish the gateway's captured calls, then read the ``bifrost.gateway.calls`` rows matching ``where``."""
    server.flush_bifrost()
    query = f"SELECT {columns} FROM bifrost.gateway.calls WHERE {where} ORDER BY started_at"
    return Bifrost(client=client_of(server)).sql(query).to_arrow().to_pylist()


def assert_upstream_credentials(upstream: Receiver, header: str, value: str, token: str) -> None:
    """Every upstream request carried ``header: value`` as its only credential, never the caller token."""
    assert upstream.deliveries
    for delivery in upstream.deliveries:
        assert delivery.headers[header] == value
        assert {"authorization", "x-api-key", "x-goog-api-key"} & set(delivery.headers) == {header}
        assert token not in delivery.path
        assert all(token not in value for value in delivery.headers.values())
        assert not any(name.startswith("x-wyrd") for name in delivery.headers)


def usage(rows: list[dict[str, Any]]) -> set[tuple[str, str]]:
    """Distinct usage amounts across ``rows``."""
    return {(u["dimension"], u["quantity"]) for row in rows for u in row["usage"] or []}
