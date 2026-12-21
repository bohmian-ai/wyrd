"""Regression tests for `scripts/gen_ts_types.py`.

Exercises both SDK and SPA audiences, shared mode-sensitive definitions
(`AlterTableRequest` and `BifrostTableDescription` through `FieldSpec`),
Card specialization, browser-only root isolation, nested field propagation,
live Rust serialized wire fixtures compiled against `spa/generated/contracts.ts`,
problem example validation, idempotent byte-compared writes (preserving
mtimes), and loud failure on missing roots, unresolved refs, conflicting
definition names (including synthesized Card envelope collisions), and
unsupported schema constructs (including 2020-12 `prefixItems` tuples).
"""

from __future__ import annotations

import copy
import json
import os
import subprocess
import sys
import tempfile
import time
from functools import lru_cache
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from scripts import gen_ts_types


@lru_cache(maxsize=1)
def _load_real_bundle() -> dict:
    """Invoke `gen_schemas contracts` once to obtain the authoritative transient bundle."""
    proc = subprocess.run(
        [
            "cargo",
            "run",
            "--locked",
            "-p",
            "wyrd-spec",
            "--example",
            "gen_schemas",
            "--features",
            "server",
            "--",
            "contracts",
        ],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads(proc.stdout)


@lru_cache(maxsize=1)
def _load_real_serialized_fixtures() -> dict:
    """Invoke `gen_schemas sample-fixtures` to obtain live Rust serde_json outputs."""
    proc = subprocess.run(
        [
            "cargo",
            "run",
            "--locked",
            "-p",
            "wyrd-spec",
            "--example",
            "gen_schemas",
            "--features",
            "server",
            "--",
            "sample-fixtures",
        ],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads(proc.stdout)


def _assert_system_exit(fn, expected_substring: str) -> None:
    try:
        fn()
    except SystemExit as exc:
        msg = str(exc)
        assert expected_substring in msg, f"expected {expected_substring!r} in {msg!r}"
        return
    raise AssertionError(
        f"expected SystemExit containing {expected_substring!r}, but call succeeded"
    )


def test_both_audiences_and_sdk_export_parity() -> None:
    bundle = _load_real_bundle()
    sdk_nodes = gen_ts_types.lower(bundle, audience="sdk")
    spa_nodes = gen_ts_types.lower(bundle, audience="spa")

    for spa_only in (
        "BrowserSessionView",
        "BrowserSessionsResponse",
        "BrowserCredential",
        "LoginMethodsResponse",
        "DiscoveryPage",
        "PermissionCatalog",
        "CreateUserCredentialRequest",
    ):
        assert spa_only in spa_nodes
        assert spa_only not in sdk_nodes

    for shared in (
        "CurrentUserProfile",
        "CredentialListQuery",
        "CredentialListResponse",
        "CredentialMetadata",
        "IssuedCredential",
        "CardSummary",
        "RelatedCardsResponse",
        "VerificationExecutionState",
        "VerificationDetails",
        "InvocationPage",
        "Publication",
        "PublicationPage",
        "FindingFeedbackPage",
        "RunRecord",
        "RunFile",
        "RunArtifact",
        "MetricPoint",
        "RegisteredCard",
        "RegisteredUntypedCard",
        "TypedCardKind",
    ):
        assert shared in spa_nodes
        assert shared in sdk_nodes

    for sdk_only in (
        "AlterTableRequest",
        "BifrostTableDescription",
        "GatewayOverviewView",
        "UsageReport",
    ):
        assert sdk_only in sdk_nodes
        assert sdk_only not in spa_nodes

    session_node = spa_nodes["BrowserSessionView"]
    assert session_node[0] == "object"
    fields = {key: (expr, req) for key, expr, req, _ in session_node[1]}
    assert fields["credential"] == (("ref", "BrowserCredential"), True)
    assert fields["principal_kind"] == (("ref", "PrincipalKindTag"), True)
    assert fields["username"][1] is True
    cred_node = spa_nodes["BrowserCredential"]
    assert cred_node[0] == "alias"
    assert (
        gen_ts_types.TypeScript().expr(cred_node[1])
        == '"sso" | "api_key" | "password" | "social"'
    )


def test_split_mode_sensitive_field_spec_request_vs_response() -> None:
    bundle = _load_real_bundle()
    sdk_nodes = gen_ts_types.lower(bundle, audience="sdk")
    field_spec_def = gen_ts_types.target(bundle["roots"], "BifrostFieldSpec")
    field_spec_input = f"{field_spec_def}Input"
    assert field_spec_def in sdk_nodes
    assert field_spec_input in sdk_nodes

    alter_fields = {key: expr for key, expr, _, _ in sdk_nodes["AlterTableRequest"][1]}
    desc_fields = {
        key: expr for key, expr, _, _ in sdk_nodes["BifrostTableDescription"][1]
    }
    assert alter_fields["add_columns"] == ("array", ("ref", field_spec_input))
    assert desc_fields["user_fields"] == ("array", ("ref", field_spec_def))

    out_fields = {key: (expr, req) for key, expr, req, _ in sdk_nodes[field_spec_def][1]}
    in_fields = {
        key: (expr, req) for key, expr, req, _ in sdk_nodes[field_spec_input][1]
    }
    assert out_fields["nullable"][1] is True
    assert in_fields["nullable"][1] is False
    assert gen_ts_types.TypeScript().expr(out_fields["nullable"][0]) == "boolean"
    assert gen_ts_types.TypeScript().expr(in_fields["nullable"][0]) == "boolean"


def test_card_specialization_matches_rust_typed_kinds() -> None:
    bundle = _load_real_bundle()
    expected_kinds = bundle["typed_card_kinds"]
    for audience in ("sdk", "spa"):
        nodes = gen_ts_types.lower(bundle, audience=audience)
        for kind in expected_kinds:
            assert f"Registered{kind}Card" in nodes, f"{audience}: Registered{kind}Card"
        assert "RegisteredUntypedCard" in nodes
        assert "RegisteredCard" in nodes
        typed_union = gen_ts_types.TypeScript().expr(nodes["TypedCardKind"][1])
        assert typed_union == " | ".join(json.dumps(k) for k in expected_kinds)


def test_browser_only_root_and_nested_field_change_reflect_in_spa_only() -> None:
    bundle = _load_real_bundle()
    mutated = copy.deepcopy(bundle)
    mutated["$defs"]["BrowserOnlySyntheticRead"] = {
        "type": "object",
        "properties": {
            "nested": {"$ref": "#/$defs/SyntheticNestedPayload"},
        },
        "required": ["nested"],
    }
    mutated["$defs"]["SyntheticNestedPayload"] = {
        "type": "object",
        "properties": {
            "added_flag": {"type": "boolean"},
        },
        "required": ["added_flag"],
    }
    mutated["roots"]["BrowserOnlySyntheticRead"] = {
        "$ref": "#/$defs/BrowserOnlySyntheticRead"
    }
    mutated["root_meta"]["BrowserOnlySyntheticRead"] = {
        "audience": "spa",
        "direction": "output",
    }

    sdk_text, _ = gen_ts_types.render_sdk(mutated)
    spa_text, _ = gen_ts_types.render_spa(mutated)
    assert "BrowserOnlySyntheticRead" not in sdk_text
    assert "export interface BrowserOnlySyntheticRead {" in spa_text
    assert "readonly added_flag: boolean;" in spa_text


def test_problem_examples_and_tenant_slug_constants_render() -> None:
    bundle = _load_real_bundle()
    spa_text, _ = gen_ts_types.render_spa(bundle)
    assert "export type WyrdErrorCode =" in spa_text
    assert "export const PROBLEM_EXAMPLES =" in spa_text
    assert "export type ProblemKind = keyof typeof PROBLEM_EXAMPLES;" in spa_text
    assert (
        'export const TENANT_SLUG_PATTERN_SOURCE = "^[a-z0-9][a-z0-9_-]{0,62}$" as const;'
        in spa_text
    )
    assert "export const TENANT_SLUG_MIN_LEN = 1 as const;" in spa_text
    assert "export const TENANT_SLUG_MAX_LEN = 63 as const;" in spa_text


def test_live_rust_serialized_fixtures_typecheck_against_generated_contracts() -> None:
    """Compile real serde_json Rust payloads directly against `spa/generated/contracts.ts`."""
    fixtures = _load_real_serialized_fixtures()
    ui_dir = ROOT / "crates/wyrd/wyrd-server/wyrd-ui"
    contracts_rel = (ui_dir / "spa/generated/contracts.ts").resolve()
    with tempfile.TemporaryDirectory(dir=ui_dir) as tmpdir:
        check_file = Path(tmpdir) / "live_rust_fixtures.ts"
        tsconfig = Path(tmpdir) / "tsconfig.json"
        rel_import = os.path.relpath(contracts_rel, tmpdir).replace("\\", "/")
        if rel_import.endswith(".ts"):
            rel_import = rel_import[:-3]
        lines = [
            f'import type {{ BrowserSessionView, BrowserSessionsResponse, LoginMethodsResponse, CurrentUserProfile, CredentialListResponse, IssuedCredential, WyrdProblem }} from "{rel_import}";',
            f"export const s1: BrowserSessionView = {json.dumps(fixtures['BrowserSessionView_password'])};",
            f"export const s2: BrowserSessionView = {json.dumps(fixtures['BrowserSessionView_sso'])};",
            f"export const s3: BrowserSessionsResponse = {json.dumps(fixtures['BrowserSessionsResponse'])};",
            f"export const m1: LoginMethodsResponse = {json.dumps(fixtures['LoginMethodsResponse'])};",
            f"export const p1: CurrentUserProfile = {json.dumps(fixtures['CurrentUserProfile'])};",
            f"export const c1: CredentialListResponse = {json.dumps(fixtures['CredentialListResponse'])};",
            f"export const i1: IssuedCredential = {json.dumps(fixtures['IssuedCredential'])};",
            f"export const e1: WyrdProblem = {json.dumps(fixtures['WyrdProblem'])};",
        ]
        check_file.write_text("\n".join(lines) + "\n", encoding="utf-8")
        tsconfig.write_text(
            json.dumps(
                {
                    "compilerOptions": {
                        "strict": True,
                        "noEmit": True,
                        "target": "ES2022",
                        "module": "ESNext",
                        "moduleResolution": "Bundler",
                        "skipLibCheck": True,
                    },
                    "include": ["live_rust_fixtures.ts"],
                }
            ),
            encoding="utf-8",
        )
        proc = subprocess.run(
            ["pnpm", "--dir", str(ui_dir), "exec", "tsc", "--noEmit", "-p", str(tsconfig)],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        assert proc.returncode == 0, f"tsc failed on live Rust fixtures:\n{proc.stdout}\n{proc.stderr}"


def test_failure_modes_name_owning_type() -> None:
    bundle = _load_real_bundle()

    # Missing root in `roots`.
    missing_root = copy.deepcopy(bundle)
    missing_root["root_meta"]["GhostRoot"] = {"audience": "spa", "direction": "output"}
    _assert_system_exit(lambda: gen_ts_types.lower(missing_root, audience="spa"), "GhostRoot")

    # Unresolved `$ref`.
    bad_ref = copy.deepcopy(bundle)
    bad_ref["$defs"]["BrokenRefRoot"] = {
        "type": "object",
        "properties": {"item": {"$ref": "#/$defs/DoesNotExistType"}},
        "required": ["item"],
    }
    bad_ref["roots"]["BrokenRefRoot"] = {"$ref": "#/$defs/BrokenRefRoot"}
    bad_ref["root_meta"]["BrokenRefRoot"] = {"audience": "spa", "direction": "output"}
    _assert_system_exit(lambda: gen_ts_types.lower(bad_ref, audience="spa"), "DoesNotExistType")

    # Conflicting duplicate root names targeting one definition.
    dup_target = copy.deepcopy(bundle)
    dup_target["roots"]["DuplicateSessionAlias"] = {"$ref": "#/$defs/BrowserSessionView"}
    dup_target["root_meta"]["DuplicateSessionAlias"] = {"audience": "spa", "direction": "output"}
    _assert_system_exit(
        lambda: gen_ts_types.lower(dup_target, audience="spa"), "BrowserSessionView"
    )

    # Draft-07 tuple-form array (`items: [...]`) fails in both audiences.
    for audience in ("sdk", "spa"):
        unsupported = copy.deepcopy(bundle)
        unsupported["$defs"]["UnsupportedTupleRoot"] = {
            "type": "object",
            "properties": {
                "pair": {"type": "array", "items": [{"type": "string"}, {"type": "integer"}]}
            },
            "required": ["pair"],
        }
        unsupported["roots"]["UnsupportedTupleRoot"] = {"$ref": "#/$defs/UnsupportedTupleRoot"}
        unsupported["root_meta"]["UnsupportedTupleRoot"] = {
            "audience": audience,
            "direction": "output",
        }
        _assert_system_exit(
            lambda aud=audience, doc=unsupported: gen_ts_types.lower(doc, audience=aud),
            "UnsupportedTupleRoot",
        )

    # JSON Schema 2020-12 `prefixItems` tuple fails in both audiences (never widens to JsonValue[]).
    for audience in ("sdk", "spa"):
        prefix_tuple = copy.deepcopy(bundle)
        prefix_tuple["$defs"]["PrefixTupleContract"] = {
            "type": "object",
            "properties": {
                "coords": {
                    "type": "array",
                    "prefixItems": [{"type": "number"}, {"type": "number"}],
                }
            },
            "required": ["coords"],
        }
        prefix_tuple["roots"]["PrefixTupleContract"] = {"$ref": "#/$defs/PrefixTupleContract"}
        prefix_tuple["root_meta"]["PrefixTupleContract"] = {
            "audience": audience,
            "direction": "output",
        }
        _assert_system_exit(
            lambda aud=audience, doc=prefix_tuple: gen_ts_types.lower(doc, audience=aud),
            "PrefixTupleContract",
        )

    # Synthesized Card envelope collision (`RegisteredCard` registered as integer) fails in both audiences,
    # both directly as a root and indirectly via a typed Card spec dependency (`DataSpec.count`).
    for audience in ("sdk", "spa"):
        collision = copy.deepcopy(bundle)
        collision["$defs"]["RegisteredCard"] = {"type": "integer"}
        collision["roots"]["RegisteredCard"] = {"$ref": "#/$defs/RegisteredCard"}
        collision["root_meta"]["RegisteredCard"] = {
            "audience": audience,
            "direction": "output",
        }
        _assert_system_exit(
            lambda aud=audience, doc=collision: gen_ts_types.lower(doc, audience=aud),
            "RegisteredCard",
        )

        indirect = copy.deepcopy(bundle)
        indirect["$defs"]["RegisteredCard"] = {"type": "integer"}
        indirect["$defs"]["DataSpec"]["properties"]["__collision_probe"] = {
            "$ref": "#/$defs/RegisteredCard"
        }
        _assert_system_exit(
            lambda aud=audience, doc=indirect: gen_ts_types.lower(doc, audience=aud),
            "RegisteredCard",
        )


def test_write_if_changed_preserves_bytes_and_mtime_on_second_run() -> None:
    bundle = _load_real_bundle()
    sdk_text, _ = gen_ts_types.render_sdk(bundle)
    spa_text, _ = gen_ts_types.render_spa(bundle)
    with tempfile.TemporaryDirectory() as tmpdir:
        sdk_path = Path(tmpdir) / "card-types.ts"
        spa_path = Path(tmpdir) / "contracts.ts"
        assert gen_ts_types.write_if_changed(sdk_path, sdk_text) is True
        assert gen_ts_types.write_if_changed(spa_path, spa_text) is True
        sdk_mtime = sdk_path.stat().st_mtime_ns
        spa_mtime = spa_path.stat().st_mtime_ns
        time.sleep(0.02)
        assert gen_ts_types.write_if_changed(sdk_path, sdk_text) is False
        assert gen_ts_types.write_if_changed(spa_path, spa_text) is False
        assert sdk_path.stat().st_mtime_ns == sdk_mtime
        assert spa_path.stat().st_mtime_ns == spa_mtime


def _run_all() -> None:
    tests = [
        (name, fn)
        for name, fn in sorted(globals().items())
        if name.startswith("test_") and callable(fn)
    ]
    assert tests, "no top-level test_* functions discovered"
    for name, fn in tests:
        fn()
        print(f"PASS {name}")
    print(f"Ran {len(tests)} tests: OK")


if __name__ == "__main__":
    _run_all()
