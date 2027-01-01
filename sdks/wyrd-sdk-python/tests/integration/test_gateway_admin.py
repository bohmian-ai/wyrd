"""An administrator configures the gateway: provider credentials, deployments, and capture.

Credentials are written with the in-process ``wyrd gateway credential``
commands, because ``Gateway`` deliberately reads them but never writes one.
"""

from __future__ import annotations

from typing import Literal

import pytest
from wyrd import WyrdError
from wyrd.client import WyrdClient
from wyrd.gateway_admin import Gateway, ProviderDeployment
from wyrd.testing import WyrdTestServer, cli

pytestmark = pytest.mark.integration


def environment_credential(name: str) -> dict[str, object]:
    """A provider credential named ``name`` that the server resolves from its ``test-provider-key`` binding."""
    return {
        "name": name,
        "provider": "openai",
        "source": {"environment": {"binding": "test-provider-key"}},
    }


def deployment(name: str, credential: str) -> ProviderDeployment:
    """An ``openai`` deployment named ``name`` that authenticates with ``credential``."""
    return {
        "name": name,
        "adapter": "openai",
        "auth": {"bearer": {"credential": credential}},
        "capabilities": ["chat_completions"],
    }


@pytest.fixture(scope="module")
def gateway(wyrd_server: WyrdTestServer) -> Gateway:
    """The deployment administrator's Gateway handle, resolved from the environment."""
    return Gateway()


def test_cli_written_credential_reads_back_through_the_gateway(gateway: Gateway) -> None:
    written = cli.put_provider_credential(environment_credential("read-back-key"))

    assert (written["name"], written["source"], written["state"]) == (
        "read-back-key",
        {"environment": {"binding": "test-provider-key"}},
        "active",
    )
    assert gateway.credential("read-back-key") == written
    assert "read-back-key" in [credential["name"] for credential in gateway.credentials()]


def test_deployment_round_trips(gateway: Gateway) -> None:
    cli.put_provider_credential(environment_credential("round-trip-key"))
    primary = deployment("round-trip", "round-trip-key")

    stored = {**primary, "access": "open"}
    assert gateway.put_deployment(primary) == stored
    assert gateway.deployment("round-trip") == stored
    assert stored in gateway.deployments()

    gateway.delete_deployment("round-trip")
    with pytest.raises(WyrdError) as deleted:
        gateway.deployment("round-trip")
    assert deleted.value.code == "WYRD_GATEWAY_404_RESOURCE_NOT_FOUND"


def test_deployment_without_capabilities_is_refused(gateway: Gateway) -> None:
    cli.put_provider_credential(environment_credential("no-capability-key"))

    with pytest.raises(WyrdError) as refused:
        gateway.put_deployment(
            {**deployment("no-capability", "no-capability-key"), "capabilities": []}
        )
    assert refused.value.code == "WYRD_GATEWAY_400_INVALID_CONFIGURATION"


@pytest.mark.parametrize(
    ("adapter", "model"),
    [
        ("deepseek", "deepseek-flash"),
        ("mistral", "mistral-large-4-0"),
        ("meta", "muse-spark-1.3"),
    ],
)
def test_a_built_in_round_trips_beside_a_custom_provider_of_its_name(
    gateway: Gateway, adapter: Literal["deepseek", "mistral", "meta"], model: str
) -> None:
    for name, provider in (("own-key", adapter), ("built-in-key", f"builtin:{adapter}")):
        written = cli.put_provider_credential(
            {
                "name": name,
                "provider": provider,
                "source": {"managed_secret": {"secret": "sk-write-only"}},
            }
        )
        assert (written["provider"], written["source"]) == (provider, "managed_secret")
        assert gateway.credential(name) == written
    target: ProviderDeployment = {
        "name": adapter,
        "adapter": adapter,
        "auth": {"bearer": {"credential": "built-in-key"}},
        "models": [model],
    }

    assert gateway.put_deployment(target) == {**target, "access": "open"}
    with pytest.raises(WyrdError) as crossed:
        gateway.put_deployment({**target, "auth": {"bearer": {"credential": "own-key"}}})
    assert crossed.value.code == "WYRD_GATEWAY_400_INVALID_CONFIGURATION"
    assert gateway.deployment(adapter) == {**target, "access": "open"}
    gateway.delete_deployment(adapter)


@pytest.mark.parametrize("adapter", ["grok"])
def test_a_built_in_that_is_not_enabled_cannot_be_written(
    gateway: Gateway, adapter: Literal["grok"]
) -> None:
    cli.put_provider_credential(environment_credential("not-enabled-key"))

    with pytest.raises(WyrdError) as key:
        cli.put_provider_credential(
            {
                "name": f"{adapter}-key",
                "provider": f"builtin:{adapter}",
                "source": {"managed_secret": {"secret": "sk-not-enabled"}},
            }
        )
    with pytest.raises(WyrdError) as target:
        gateway.put_deployment({**deployment(adapter, "not-enabled-key"), "adapter": adapter})

    assert key.value.code == "WYRD_GATEWAY_400_INVALID_CONFIGURATION"
    assert target.value.code == "WYRD_GATEWAY_400_INVALID_CONFIGURATION"
    assert f"{adapter}-key" not in [credential["name"] for credential in gateway.credentials()]
    assert adapter not in [stored["name"] for stored in gateway.deployments()]


def test_credential_in_use_cannot_be_deleted(gateway: Gateway) -> None:
    cli.put_provider_credential(environment_credential("in-use-key"))
    gateway.put_deployment(deployment("in-use", "in-use-key"))

    with pytest.raises(WyrdError) as conflict:
        cli.delete_provider_credential("in-use-key")
    gateway.delete_deployment("in-use")
    assert conflict.value.code == "WYRD_GATEWAY_409_RESOURCE_CONFLICT"


def test_deleting_a_credential_twice_succeeds(gateway: Gateway) -> None:
    cli.put_provider_credential(environment_credential("deleted-key"))

    cli.delete_provider_credential("deleted-key")
    cli.delete_provider_credential("deleted-key")

    with pytest.raises(WyrdError) as missing:
        gateway.credential("deleted-key")
    assert missing.value.code == "WYRD_GATEWAY_404_RESOURCE_NOT_FOUND"


def test_capture_policy_round_trips(gateway: Gateway) -> None:
    assert gateway.capture_policy()["mode"] == "disabled"

    capture = gateway.put_capture_policy({"mode": "payload", "payload_fields": ["request"]})
    read_back = gateway.capture_policy()
    gateway.put_capture_policy({"mode": "disabled", "payload_fields": []})

    assert (capture["mode"], capture["payload_fields"]) == ("payload", ["request"])
    assert read_back == capture


def test_gateway_reader_cannot_delete_a_deployment(
    wyrd_server: WyrdTestServer, gateway: Gateway
) -> None:
    cli.put_provider_credential(environment_credential("reader-key"))
    gateway.put_deployment(deployment("read-only", "reader-key"))
    reader = Gateway(
        WyrdClient(credential=wyrd_server.scoped_api_key("gateway_reader", ["gateway:read"]))
    )

    assert reader.deployment("read-only")["name"] == "read-only"
    with pytest.raises(WyrdError) as denied:
        reader.delete_deployment("read-only")
    gateway.delete_deployment("read-only")
    assert denied.value.code == "WYRD_PERMISSION_403_DENIED_RBAC"
