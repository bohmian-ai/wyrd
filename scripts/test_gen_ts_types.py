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
import hashlib
import json
import os
import re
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
        "UsageSummary",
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
        "TypedCardKind",
        "BifrostTableDescription",
        "UsageReport",
    ):
        assert shared in spa_nodes
        assert shared in sdk_nodes

    for sdk_only in (
        "AlterTableRequest",
        "RunningQuerySummary",
        "GatewayStatusView",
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


def test_exact_integers_admit_bigint_in_the_browser_only() -> None:
    bundle = _load_real_bundle()
    report = "interface UsageReport {"
    spa = gen_ts_types.render_spa(bundle)[0].split(report)[1].split("\n}")[0]
    sdk = gen_ts_types.render_sdk(bundle)[0].split(report)[1].split("\n}")[0]
    assert "readonly total_bytes: number | bigint;" in spa
    assert "readonly total_bytes: number;" in sdk
    assert "readonly meter_version: number;" in spa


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


def test_mutated_browser_projection_typechecks_trips_build_rs_staleness_and_preserves_mtime() -> None:
    """Prove a real BrowserSessionView schema mutation compiles a consumer, trips
    the real `wyrd-server/build.rs` freshness gate until rebuilt, changes the
    emitted asset/ETag on rebuild, and preserves bytes + `st_mtime_ns` on
    unchanged regeneration — in seconds without a detached worktree or monolith
    recompile.
    """
    bundle = _load_real_bundle()
    mutated = copy.deepcopy(bundle)
    mutated["$defs"]["BrowserSessionView"]["properties"]["__verify_nested_probe"] = {
        "type": ["string", "null"]
    }

    base_spa_text, _ = gen_ts_types.render_spa(bundle)
    mutated_spa_text, _ = gen_ts_types.render_spa(mutated)
    assert "__verify_nested_probe?: string | null;" in mutated_spa_text
    assert base_spa_text != mutated_spa_text

    ui_dir = ROOT / "crates" / "wyrd" / "wyrd-server" / "wyrd-ui"
    build_rs = ROOT / "crates" / "wyrd" / "wyrd-server" / "build.rs"

    with tempfile.TemporaryDirectory() as tmpdir:
        tmp = Path(tmpdir)
        # 1. Compile a strict TypeScript consumer requiring the mutated field.
        mutated_contracts = tmp / "contracts.ts"
        mutated_contracts.write_text(mutated_spa_text, encoding="utf-8")
        probe_ts = tmp / "probe.ts"
        probe_ts.write_text(
            "import type { BrowserSessionView } from './contracts';\n"
            "export function readProbe(view: BrowserSessionView): string | null | undefined {\n"
            "  return view.__verify_nested_probe;\n"
            "}\n",
            encoding="utf-8",
        )
        tsconfig = tmp / "tsconfig.json"
        tsconfig.write_text(
            json.dumps(
                {
                    "compilerOptions": {
                        "target": "ES2022",
                        "module": "ESNext",
                        "moduleResolution": "Bundler",
                        "strict": True,
                        "noEmit": True,
                    },
                    "files": [str(mutated_contracts), str(probe_ts)],
                }
            ),
            encoding="utf-8",
        )
        subprocess.run(
            ["pnpm", "--dir", str(ui_dir), "exec", "tsc", "-p", str(tsconfig)],
            cwd=ROOT,
            check=True,
            capture_output=True,
            text=True,
        )

        # 2. Compile the real dependency-free `wyrd-server/build.rs` once directly.
        build_bin = tmp / "wyrd_server_build"
        subprocess.run(
            [
                "rustc",
                "--edition=2024",
                str(build_rs),
                "-o",
                str(build_bin),
            ],
            cwd=ROOT,
            check=True,
            capture_output=True,
            text=True,
        )

        # Construct a disposable manifest layout matching `wyrd-server/build.rs`'s watched inputs.
        manifest_dir = tmp / "crates" / "wyrd" / "wyrd-server"
        (tmp / "examples" / "quickstarts").mkdir(parents=True)
        (tmp / "examples" / "setup-check").mkdir(parents=True)
        fake_ui = manifest_dir / "wyrd-ui"
        contracts_path = fake_ui / "spa" / "generated" / "contracts.ts"
        contracts_path.parent.mkdir(parents=True)
        (fake_ui / "brand").mkdir(parents=True)
        (fake_ui / "brand" / "palette.json").write_text("{}", encoding="utf-8")
        for filename in ("package.json", "pnpm-lock.yaml", "vite.config.ts", "tsconfig.json"):
            (fake_ui / filename).write_text("{}", encoding="utf-8")
        contracts_path.write_text(base_spa_text, encoding="utf-8")

        dist_dir = fake_ui / "dist-spa"
        assets_dir = dist_dir / "assets"
        assets_dir.mkdir(parents=True)
        out_dir = tmp / "out"
        out_dir.mkdir(parents=True)
        env = {
            **os.environ,
            "CARGO_MANIFEST_DIR": str(manifest_dir),
            "OUT_DIR": str(out_dir),
            "WYRD_REQUIRE_SPA": "1",
        }
        env.pop("WYRD_SPA_DIST_DIR", None)
        env.pop("WYRD_SKIP_SPA_FRESHNESS_CHECK", None)

        time.sleep(0.02)
        (assets_dir / "index-11111111.js").write_text("console.log('v1');", encoding="utf-8")
        (dist_dir / "index.html").write_text(
            '<!doctype html><script type="module" src="/assets/index-11111111.js"></script>',
            encoding="utf-8",
        )

        def _extract_etags(generated_rs: str, asset_url: str) -> tuple[str, str]:
            index_match = re.search(
                r'pub const SPA_INDEX_ETAG: &str = ("(?:\\.|[^"\\])*");',
                generated_rs,
            )
            assert index_match is not None, f"missing SPA_INDEX_ETAG in:\n{generated_rs}"
            index_etag = json.loads(index_match.group(1))
            assert len(index_etag) > 2 and index_etag.startswith('"') and index_etag.endswith('"'), (
                f"expected non-empty quoted SPA_INDEX_ETAG, got {index_etag!r}"
            )
            asset_match = re.search(
                rf'\(\s*{re.escape(json.dumps(asset_url))},\s*"(?:\\.|[^"\\])*",\s*("(?:\\.|[^"\\])*"),\s*include_bytes!\(',
                generated_rs,
            )
            assert asset_match is not None, f"missing asset entry for {asset_url} in:\n{generated_rs}"
            asset_etag = json.loads(asset_match.group(1))
            assert len(asset_etag) > 2 and asset_etag.startswith('"') and asset_etag.endswith('"'), (
                f"expected non-empty quoted asset ETag for {asset_url}, got {asset_etag!r}"
            )
            return index_etag, asset_etag

        # 2a. Fresh build succeeds with non-empty index & entry asset ETags.
        fresh = subprocess.run([str(build_bin)], env=env, capture_output=True, text=True)
        assert fresh.returncode == 0, f"fresh build.rs failed: {fresh.stderr}"
        v1_generated = (out_dir / "spa_assets.rs").read_text(encoding="utf-8")
        assert "SPA_EMBEDDED: bool = true;" in v1_generated
        assert "/assets/index-11111111.js" in v1_generated
        v1_index_etag, v1_asset_etag = _extract_etags(v1_generated, "/assets/index-11111111.js")

        # 2b. Regenerating mutated contracts.ts invalidates the bundle until rebuilt.
        time.sleep(0.02)
        assert gen_ts_types.write_if_changed(contracts_path, mutated_spa_text) is True
        stale = subprocess.run([str(build_bin)], env=env, capture_output=True, text=True)
        assert stale.returncode != 0, "expected stale build.rs failure after contracts.ts mutation"
        assert "stale local SPA build" in stale.stderr, stale.stderr

        # 2c. Rebuilding dist-spa restores freshness with new hashed asset and independently changed ETags.
        time.sleep(0.02)
        (assets_dir / "index-11111111.js").unlink()
        (assets_dir / "index-22222222.js").write_text("console.log('v2');", encoding="utf-8")
        (dist_dir / "index.html").write_text(
            '<!doctype html><script type="module" src="/assets/index-22222222.js"></script>',
            encoding="utf-8",
        )
        rebuilt = subprocess.run([str(build_bin)], env=env, capture_output=True, text=True)
        assert rebuilt.returncode == 0, f"rebuilt build.rs failed: {rebuilt.stderr}"
        v2_generated = (out_dir / "spa_assets.rs").read_text(encoding="utf-8")
        assert "/assets/index-22222222.js" in v2_generated
        assert v1_generated != v2_generated
        v2_index_etag, v2_asset_etag = _extract_etags(v2_generated, "/assets/index-22222222.js")
        assert v1_index_etag != v2_index_etag, (
            f"changed index.html bytes must change SPA_INDEX_ETAG: {v1_index_etag} == {v2_index_etag}"
        )
        assert v1_asset_etag != v2_asset_etag, (
            f"changed entry JS bytes must change asset ETag: {v1_asset_etag} == {v2_asset_etag}"
        )

        # 2d. Unchanged regeneration of the mutated projection preserves SHA-256,
        # exact nanosecond mtime, build.rs freshness, and emitted ETags.
        mtime_before = contracts_path.stat().st_mtime_ns
        sha_before = hashlib.sha256(contracts_path.read_bytes()).hexdigest()
        time.sleep(0.02)
        assert gen_ts_types.write_if_changed(contracts_path, mutated_spa_text) is False
        assert contracts_path.stat().st_mtime_ns == mtime_before
        assert hashlib.sha256(contracts_path.read_bytes()).hexdigest() == sha_before
        still_fresh = subprocess.run([str(build_bin)], env=env, capture_output=True, text=True)
        assert still_fresh.returncode == 0, f"unchanged regen tripped freshness: {still_fresh.stderr}"
        v3_generated = (out_dir / "spa_assets.rs").read_text(encoding="utf-8")
        v3_index_etag, v3_asset_etag = _extract_etags(v3_generated, "/assets/index-22222222.js")
        assert v3_index_etag == v2_index_etag, (
            f"unchanged regen altered SPA_INDEX_ETAG: {v2_index_etag} != {v3_index_etag}"
        )
        assert v3_asset_etag == v2_asset_etag, (
            f"unchanged regen altered asset ETag: {v2_asset_etag} != {v3_asset_etag}"
        )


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
