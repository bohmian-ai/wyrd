"""Regression tests for `scripts/gen_ts_types.py`.

Exercises both SDK and SPA audiences, shared mode-sensitive definitions
(`AlterTableRequest` and `BifrostTableDescription` through `FieldSpec`),
Card specialization, browser-only root isolation, nested field propagation,
problem example validation, idempotent byte-compared writes (preserving
mtimes), and loud failure on missing roots, unresolved refs, conflicting
definition names, and unsupported schema constructs.
"""

from __future__ import annotations

import copy
import json
import os
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

from scripts import gen_ts_types

ROOT = Path(__file__).resolve().parent.parent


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


class GenTsTypesTests(unittest.TestCase):
    bundle: dict

    @classmethod
    def setUpClass(cls) -> None:
        cls.bundle = _load_real_bundle()

    def test_both_audiences_and_sdk_export_parity(self) -> None:
        sdk_nodes = gen_ts_types.lower(self.bundle, audience="sdk")
        spa_nodes = gen_ts_types.lower(self.bundle, audience="spa")

        # SPA-only browser auth/session/catalog types stay out of the SDK surface.
        for spa_only in (
            "BrowserSessionView",
            "BrowserSessionsResponse",
            "BrowserCredential",
            "LoginMethodsResponse",
            "DiscoveryPage",
            "PermissionCatalog",
            "CreateUserCredentialRequest",
        ):
            self.assertIn(spa_only, spa_nodes)
            self.assertNotIn(spa_only, sdk_nodes)

        # Shared Account/Card/Execution/Run types appear in both audiences.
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
            self.assertIn(shared, spa_nodes)
            self.assertIn(shared, sdk_nodes)

        # SDK-only types stay out of the SPA surface.
        for sdk_only in (
            "AlterTableRequest",
            "BifrostTableDescription",
            "GatewayOverviewView",
            "UsageReport",
        ):
            self.assertIn(sdk_only, sdk_nodes)
            self.assertNotIn(sdk_only, spa_nodes)

        # BrowserSessionView.credential is a required serialized enum, not an optional object.
        session_node = spa_nodes["BrowserSessionView"]
        self.assertEqual(session_node[0], "object")
        fields = {key: (expr, req) for key, expr, req, _ in session_node[1]}
        self.assertEqual(fields["credential"], (("ref", "BrowserCredential"), True))
        self.assertEqual(fields["principal_kind"], (("ref", "PrincipalKindTag"), True))
        self.assertEqual(fields["username"][1], True)
        cred_node = spa_nodes["BrowserCredential"]
        self.assertEqual(cred_node[0], "alias")
        self.assertEqual(
            gen_ts_types.TypeScript().expr(cred_node[1]),
            '"sso" | "api_key" | "password" | "social"',
        )

    def test_split_mode_sensitive_field_spec_request_vs_response(self) -> None:
        sdk_nodes = gen_ts_types.lower(self.bundle, audience="sdk")
        field_spec_def = gen_ts_types.target(self.bundle["roots"], "BifrostFieldSpec")
        field_spec_input = f"{field_spec_def}Input"
        self.assertIn(field_spec_def, sdk_nodes)
        self.assertIn(field_spec_input, sdk_nodes)

        # AlterTableRequest references the input-mode copy; BifrostTableDescription references output mode.
        alter_fields = {key: expr for key, expr, _, _ in sdk_nodes["AlterTableRequest"][1]}
        desc_fields = {key: expr for key, expr, _, _ in sdk_nodes["BifrostTableDescription"][1]}
        self.assertEqual(alter_fields["add_columns"], ("array", ("ref", field_spec_input)))
        self.assertEqual(desc_fields["user_fields"], ("array", ("ref", field_spec_def)))

        # Output mode requires defaulted `nullable`; input mode keeps `nullable` optional.
        out_fields = {key: (expr, req) for key, expr, req, _ in sdk_nodes[field_spec_def][1]}
        in_fields = {key: (expr, req) for key, expr, req, _ in sdk_nodes[field_spec_input][1]}
        self.assertTrue(out_fields["nullable"][1], "output FieldSpec.nullable must be required")
        self.assertFalse(in_fields["nullable"][1], "input FieldSpecInput.nullable must be optional")
        # Both modes keep boolean (not null) for nullable, distinguishing omission from null.
        self.assertEqual(gen_ts_types.TypeScript().expr(out_fields["nullable"][0]), "boolean")
        self.assertEqual(gen_ts_types.TypeScript().expr(in_fields["nullable"][0]), "boolean")

    def test_card_specialization_matches_rust_typed_kinds(self) -> None:
        expected_kinds = self.bundle["typed_card_kinds"]
        for audience in ("sdk", "spa"):
            nodes = gen_ts_types.lower(self.bundle, audience=audience)
            for kind in expected_kinds:
                self.assertIn(f"Registered{kind}Card", nodes, f"{audience}: Registered{kind}Card")
            self.assertIn("RegisteredUntypedCard", nodes)
            self.assertIn("RegisteredCard", nodes)
            typed_union = gen_ts_types.TypeScript().expr(nodes["TypedCardKind"][1])
            self.assertEqual(typed_union, " | ".join(json.dumps(k) for k in expected_kinds))

    def test_browser_only_root_and_nested_field_change_reflect_in_spa_only(self) -> None:
        mutated = copy.deepcopy(self.bundle)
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
        self.assertNotIn("BrowserOnlySyntheticRead", sdk_text)
        self.assertIn("export interface BrowserOnlySyntheticRead {", spa_text)
        self.assertIn("readonly added_flag: boolean;", spa_text)

    def test_problem_examples_and_tenant_slug_constants_render(self) -> None:
        spa_text, _ = gen_ts_types.render_spa(self.bundle)
        self.assertIn("export type WyrdErrorCode =", spa_text)
        self.assertIn("export const PROBLEM_EXAMPLES =", spa_text)
        self.assertIn("export type ProblemKind = keyof typeof PROBLEM_EXAMPLES;", spa_text)
        self.assertIn('export const TENANT_SLUG_PATTERN_SOURCE = "^[a-z0-9][a-z0-9_-]{0,62}$" as const;', spa_text)
        self.assertIn("export const TENANT_SLUG_MIN_LEN = 1 as const;", spa_text)
        self.assertIn("export const TENANT_SLUG_MAX_LEN = 63 as const;", spa_text)

    def test_failure_modes_name_owning_type(self) -> None:
        # Missing root in `roots`.
        missing_root = copy.deepcopy(self.bundle)
        missing_root["root_meta"]["GhostRoot"] = {"audience": "spa", "direction": "output"}
        with self.assertRaises(SystemExit) as ctx:
            gen_ts_types.lower(missing_root, audience="spa")
        self.assertIn("GhostRoot", str(ctx.exception))

        # Unresolved `$ref`.
        bad_ref = copy.deepcopy(self.bundle)
        bad_ref["$defs"]["BrokenRefRoot"] = {
            "type": "object",
            "properties": {"item": {"$ref": "#/$defs/DoesNotExistType"}},
            "required": ["item"],
        }
        bad_ref["roots"]["BrokenRefRoot"] = {"$ref": "#/$defs/BrokenRefRoot"}
        bad_ref["root_meta"]["BrokenRefRoot"] = {"audience": "spa", "direction": "output"}
        with self.assertRaises(SystemExit) as ctx:
            gen_ts_types.lower(bad_ref, audience="spa")
        self.assertIn("DoesNotExistType", str(ctx.exception))

        # Conflicting duplicate root names targeting one definition.
        dup_target = copy.deepcopy(self.bundle)
        dup_target["roots"]["DuplicateSessionAlias"] = {"$ref": "#/$defs/BrowserSessionView"}
        dup_target["root_meta"]["DuplicateSessionAlias"] = {"audience": "spa", "direction": "output"}
        with self.assertRaises(SystemExit) as ctx:
            gen_ts_types.lower(dup_target, audience="spa")
        self.assertIn("BrowserSessionView", str(ctx.exception))

        # Unsupported schema construct names the owning type.
        unsupported = copy.deepcopy(self.bundle)
        unsupported["$defs"]["UnsupportedTupleRoot"] = {
            "type": "object",
            "properties": {
                "pair": {"type": "array", "items": [{"type": "string"}, {"type": "number"}]}
            },
            "required": ["pair"],
        }
        unsupported["roots"]["UnsupportedTupleRoot"] = {"$ref": "#/$defs/UnsupportedTupleRoot"}
        unsupported["root_meta"]["UnsupportedTupleRoot"] = {"audience": "spa", "direction": "output"}
        with self.assertRaises(SystemExit) as ctx:
            gen_ts_types.lower(unsupported, audience="spa")
        self.assertIn("UnsupportedTupleRootPair", str(ctx.exception))

        # Problem example using an unknown error code fails generation.
        bad_example = copy.deepcopy(self.bundle)
        bad_example["problem_examples"]["denied"]["code"] = "WYRD_INVENTED_403_FAKE"
        with self.assertRaises(SystemExit) as ctx:
            gen_ts_types.render_spa(bad_example)
        self.assertIn("WYRD_INVENTED_403_FAKE", str(ctx.exception))

    def test_write_if_changed_preserves_bytes_and_mtime_on_second_run(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "contracts.ts"
            self.assertTrue(gen_ts_types.write_if_changed(out, "export const v = 1;\n"))
            old_time = time.time() - 60
            os.utime(out, (old_time, old_time))
            mtime_before = out.stat().st_mtime_ns
            self.assertFalse(gen_ts_types.write_if_changed(out, "export const v = 1;\n"))
            self.assertEqual(out.stat().st_mtime_ns, mtime_before)
            self.assertTrue(gen_ts_types.write_if_changed(out, "export const v = 2;\n"))
            self.assertGreater(out.stat().st_mtime_ns, mtime_before)


if __name__ == "__main__":
    unittest.main()
