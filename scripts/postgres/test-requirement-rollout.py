#!/usr/bin/env python3
"""Exercise a real baseline-to-candidate migration on a disposable PostgreSQL cluster.

Build the baseline server from 3cd77b26e4386263fc3727d50254f4dce8ec2a96
and the candidate server from the checkout. Run as a non-root user with
PostgreSQL 17 tools and an OpenSSL that supports Ed25519 on PATH, for example

    python3 scripts/postgres/test-requirement-rollout.py \
      --baseline-server /path/to/baseline/wyrd-server \
      --candidate-server /path/to/candidate/wyrd-server

Use --postgres-bin and --openssl if the tools are not on PATH. The test creates
and removes its own database cluster, storage and signing key. It deliberately
crashes the baseline after admitting a held job and runs the old worker against
new definitions only in this isolated cluster.
"""

import argparse
from contextlib import suppress
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid


REPO = Path(__file__).resolve().parents[2]
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def require(condition, message):
    """Fail the test with a useful diagnostic."""
    if not condition:
        raise RuntimeError(message)


def binary_digest(path):
    """Record the actual executable, independently of symlinks and filenames."""
    digest = hashlib.sha256()
    with path.open("rb") as binary:
        for block in iter(lambda: binary.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def captured_history_page(sql_log):
    """Require one complete page statement, including its safe projection."""
    prefix = "SELECT jsonb_set(h.entry, '{reason}', '\"\"'::jsonb) FROM wyrd.requirement_history h"
    require(
        sql_log.count("FROM wyrd.requirement_history h") == 1,
        "expected exactly one history page read",
    )
    statement = re.search(re.escape(prefix) + r"[^;]*?LIMIT \$11\b", sql_log)
    require(statement is not None, "history query was not captured")
    return statement.group()


def require_indexed_history(plan, index):
    """Both page shapes must use their ordered index without sorting."""
    pending = [plan]
    found = False
    while pending:
        node = pending.pop()
        kind = node["Node Type"]
        require(kind not in {"Sort", "Incremental Sort"}, f"{index} used {kind}")
        require(
            kind != "Seq Scan" or node.get("Relation Name") != "requirement_history",
            f"{index} scanned history sequentially",
        )
        found |= node.get("Index Name") == index
        pending.extend(node.get("Plans", []))
    require(found, f"history page did not use {index}")


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def run(args, env, data=None):
    """Run a fixture command without disclosing its standard output on failure."""
    result = subprocess.run(
        args,
        env=env,
        input=data,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=180,
        check=False,
    )
    require(
        result.returncode == 0,
        f"{Path(args[0]).name} {args[1:2]} failed with exit {result.returncode}: "
        f"{result.stderr[-1200:]}",
    )
    return result.stdout


def request(origin, token, path, data=None, idempotency_key=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["x-wyrd-access-token"] = f"Bearer {token}"
    if idempotency_key:
        headers["Idempotency-Key"] = idempotency_key
    body = None if data is None else json.dumps(data).encode()
    req = urllib.request.Request(origin + path, data=body, headers=headers)
    try:
        with HTTP.open(req, timeout=30) as response:
            body = response.read()
            return response.status, json.loads(body) if body else {}
    except urllib.error.HTTPError as error:
        body = error.read()
        try:
            body = json.loads(body)
        except ValueError:
            body = {}
        return error.code, body


def stop(process, graceful=False):
    """Stop only processes started by this fixture."""
    if process.poll() is not None:
        return
    if graceful:
        process.send_signal(signal.SIGTERM)
        with suppress(subprocess.TimeoutExpired):
            process.wait(timeout=45)
    if process.poll() is None:
        process.kill()
        process.wait(timeout=20)


def start(binary, env, origin, log, processes):
    with log.open("ab") as output:
        process = subprocess.Popen(
            [binary], cwd=log.parent, env=env, stdout=output, stderr=output
        )
    processes.append(process)
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        if process.poll() is not None:
            return process, False
        try:
            status, _ = request(origin, None, "/readyz")
            if status == 200:
                return process, True
        except (OSError, ValueError):
            pass
        time.sleep(1)
    stop(process)
    raise RuntimeError("server readiness timed out")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline-server", required=True, type=Path)
    parser.add_argument("--candidate-server", required=True, type=Path)
    parser.add_argument("--legacy-client", type=Path, help="baseline wyrd CLI executable")
    parser.add_argument("--legacy-python", type=Path, help="Python interpreter for baseline SDK")
    parser.add_argument("--legacy-python-path", type=Path, help="baseline SDK package root")
    parser.add_argument("--postgres-bin", type=Path)
    parser.add_argument("--openssl", default=shutil.which("openssl"))
    args = parser.parse_args()
    baseline = args.baseline_server.resolve(strict=True)
    candidate = args.candidate_server.resolve(strict=True)
    require(not baseline.samefile(candidate), "baseline and candidate must differ")
    old_hash, new_hash = binary_digest(baseline), binary_digest(candidate)
    require(old_hash != new_hash, "baseline and candidate binaries are identical")
    print(f"Baseline SHA-256 {old_hash}\nCandidate SHA-256 {new_hash}", flush=True)
    require(args.openssl, "provide an OpenSSL executable with Ed25519 support")

    def pg(tool):
        return str(args.postgres_bin / tool) if args.postgres_bin else tool

    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="wr-") as temporary:
        root = Path(temporary)
        cluster = root / "postgres"
        # Do not inherit deployment credentials or configuration from the caller.
        env = {
            "PATH": os.environ["PATH"],
            "HOME": str(root),
            "TMPDIR": str(root),
            "LC_ALL": "C",
            "APP_ENV": "development",
            "RUST_LOG": "warn",
            "WYRD_DB_MAX_CONNECTIONS": "8",
        }
        if "DYLD_LIBRARY_PATH" in os.environ:
            env["DYLD_LIBRARY_PATH"] = os.environ["DYLD_LIBRARY_PATH"]
        processes = []
        postgres_started = False
        try:
            pg_port = free_port()
            run(
                [
                    pg("initdb"),
                    "-D",
                    str(cluster),
                    "--username=wyrd_test_admin",
                    "--auth=trust",
                    "--no-locale",
                    "-E",
                    "UTF8",
                ],
                env,
            )
            try:
                run(
                    [
                        pg("pg_ctl"),
                        "-D",
                        str(cluster),
                        "-l",
                        str(root / "postgres.log"),
                        "-o",
                        f"-h 127.0.0.1 -p {pg_port} -k {root} "
                        "-c log_statement=all -c log_parameter_max_length=0",
                        "-w",
                        "start",
                    ],
                    env,
                )
            except RuntimeError as error:
                log = (root / "postgres.log").read_text(errors="replace")
                raise RuntimeError(f"{error}\n{log[-1200:]}") from error
            postgres_started = True
            admin = f"postgres://wyrd_test_admin@127.0.0.1:{pg_port}/wyrd"
            run(
                [
                    pg("createdb"),
                    "-h",
                    "127.0.0.1",
                    "-p",
                    str(pg_port),
                    "-U",
                    "wyrd_test_admin",
                    "wyrd",
                ],
                env,
            )

            def sql(query):
                return run(
                    [pg("psql"), admin, "-XAt", "-v", "ON_ERROR_STOP=1", "-c", query],
                    env,
                ).strip()

            sql(
                "CREATE ROLE wyrd_platform LOGIN; CREATE ROLE wyrd_tenant LOGIN; "
                "ALTER DATABASE wyrd OWNER TO wyrd_platform"
            )
            run(
                [
                    pg("psql"),
                    admin,
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-f",
                    str(REPO / "scripts/postgres/test-database-setup.sql"),
                ],
                env,
            )
            env["WYRD_DATABASE_URL"] = (
                f"postgres://wyrd_tenant@127.0.0.1:{pg_port}/wyrd"
            )
            env["WYRD_PLATFORM_DATABASE_URL"] = (
                f"postgres://wyrd_platform@127.0.0.1:{pg_port}/wyrd"
            )
            env["WYRD_SIGNING_KEY_FILE"] = str(root / "signing.pem")
            run(
                [
                    args.openssl,
                    "genpkey",
                    "-algorithm",
                    "Ed25519",
                    "-out",
                    env["WYRD_SIGNING_KEY_FILE"],
                ],
                env,
            )
            (root / "storage").mkdir()
            env["WYRD_STORAGE_URL"] = f"file://{root / 'storage'}"
            (root / "baseline.toml").write_text("")
            env["WYRD_CONFIG_PATH"] = str(root / "baseline.toml")

            def serving(label):
                settings = dict(env)
                port = free_port()
                settings["WYRD_SERVER_BIND"] = f"127.0.0.1:{port}"
                settings["WYRD_GRPC_BIND"] = f"127.0.0.1:{free_port()}"
                settings["WYRD_METRICS_BIND"] = f"127.0.0.1:{free_port()}"
                settings["WYRD_BIFROST_DATA_DIR"] = str(root / f"bifrost-{label}")
                return settings, f"http://127.0.0.1:{port}"

            old_env, old_origin = serving("baseline")
            run([str(baseline), "migrate"], old_env)
            old, ready = start(
                str(baseline), old_env, old_origin, root / "baseline.log", processes
            )
            require(ready, "baseline failed to start")
            setup = run(
                [
                    str(baseline),
                    "setup",
                    "--tenant",
                    "rollout-test",
                    "--server",
                    old_origin,
                    "--admin-username",
                    "rollout-admin",
                    "--admin-password-stdin",
                ],
                old_env,
                "Disposable-rollout-password-42!\n",
            )
            api_key = next(
                line.split(": ", 1)[1]
                for line in setup.splitlines()
                if line.startswith("admin_credential: ")
            )
            form = urllib.parse.urlencode(
                {
                    "grant_type": "urn:ietf:params:oauth:grant-type:token-exchange",
                    "client_id": "wyrd-cli",
                    "subject_token": api_key,
                    "subject_token_type": "urn:wyrd:oauth:token-type:api_key",
                }
            ).encode()
            with HTTP.open(
                urllib.request.Request(old_origin + "/auth/token", data=form),
                timeout=30,
            ) as response:
                token = json.load(response)["access_token"]

            def declare(origin, kind, name, spec):
                submission = {
                    "apiVersion": "wyrd/v1",
                    "kind": kind,
                    "metadata": {"name": name, "version": "1.0.0"},
                    "spec": spec,
                }
                status, result = request(
                    origin,
                    token,
                    "/v1/cards",
                    {"submissions": [submission]},
                    str(uuid.uuid4()),
                )
                require(
                    200 <= status < 300, f"{kind} declaration returned HTTP {status}"
                )
                return str(uuid.UUID(result["root"]["uid"]))

            # Hold only the test's inserted jobs so an old or new worker cannot
            # race the migration. The trigger is removed before either claim.
            def hold_queue():
                sql(
                    "CREATE FUNCTION public.hold_test_queue() RETURNS trigger LANGUAGE plpgsql "
                    "AS $$ BEGIN NEW.next_attempt_at := now() + interval '1 hour'; "
                    "RETURN NEW; END $$; CREATE TRIGGER hold_test_queue BEFORE INSERT ON "
                    "wyrd.verifier_executions FOR EACH ROW EXECUTE FUNCTION public.hold_test_queue()"
                )

            def release_queue():
                sql(
                    "DROP TRIGGER hold_test_queue ON wyrd.verifier_executions; "
                    "DROP FUNCTION public.hold_test_queue()"
                )

            def execute(origin, body):
                return request(origin, token, "/v1/verification/execute", body)

            def enqueue(origin, body):
                status, result = request(
                    origin, token, "/v1/verification/enqueue", body, str(uuid.uuid4())
                )
                require(status == 202, f"enqueue returned HTTP {status}")
                return str(uuid.UUID(result["execution_id"]))

            def wait_status(execution, terminal):
                for _ in range(30):
                    status = sql(
                        f"SELECT status FROM wyrd.verifier_executions "
                        f"WHERE execution_id = '{execution}'"
                    )
                    if status in terminal:
                        return status
                    time.sleep(1)
                raise RuntimeError(f"execution did not settle, last status {status}")

            status, _ = request(old_origin, token, "/v1/cards?kind=Service")
            require(status == 200, f"baseline listing returned HTTP {status}")
            subject = declare(old_origin, "Service", "rollout-subject", {})
            verifier = declare(
                old_origin,
                "Verifier",
                "rollout-inline",
                {
                    "inputs": {"answer": {"type": "json"}},
                    "requirements": [
                        {
                            "id": "answer",
                            "statement": "Answer is one.",
                            "check": {
                                "kind": "assert",
                                "path": "inputs.answer",
                                "operator": "equals",
                                "expected": 1,
                            },
                        }
                    ],
                },
            )
            legacy = {
                "verifier_card_uid": verifier,
                "card_uid": subject,
                "inputs": {"answer": {"kind": "json", "value": 1}},
            }
            status, before = execute(old_origin, legacy)
            require(
                status == 200 and before["outcome"]["verdict"] == "passed",
                "baseline inline execution failed",
            )

            def retained_inline(origin, execution):
                path = f"/v1/verification/executions/{execution}/details"
                for _ in range(30):
                    status, details = request(origin, token, path)
                    if status != 404:
                        break
                    time.sleep(1)
                require(
                    status == 200 and details["execution_id"] == execution,
                    f"retained inline details returned HTTP {status} or wrong identity",
                )
                outcome = details["outcome"]
                require(
                    outcome["evidence"] == legacy["inputs"]
                    and len(outcome["requirements"]) == 1
                    and outcome["requirements"][0]["id"] == "answer",
                    "missing retained check or customer evidence",
                )
                return outcome["requirements"][0]["check"], outcome["evidence"]

            retained = retained_inline(old_origin, before["execution_id"])
            require(
                retained[0]
                == {
                    "kind": "assert",
                    "path": "inputs.answer",
                    "operator": "equals",
                    "expected": 1,
                },
                "baseline did not retain the declared inline check",
            )
            hold_queue()
            queued = enqueue(old_origin, legacy)
            stop(old)
            release_queue()
            require(
                wait_status(queued, {"pending"}) == "pending",
                "legacy job was not pending",
            )

            def pins():
                return sql(
                    "SELECT card_uid, spec_hash, sub_principal_id, act_principal_id "
                    f"FROM wyrd.cards WHERE card_uid IN ('{subject}', '{verifier}') "
                    "ORDER BY card_uid"
                )

            def grants():
                return sql(
                    "SELECT b.data_tenant_id, b.id, b.role_id, b.user_id, "
                    "b.service_account_id, b.group_id, b.scope, b.source, r.permissions "
                    "FROM wyrd.auth_role_bindings b JOIN wyrd.auth_roles r "
                    "ON (r.data_tenant_id, r.id) = (b.data_tenant_id, b.role_id) "
                    f"WHERE b.data_tenant_id = (SELECT data_tenant_id FROM wyrd.cards WHERE card_uid = '{subject}') "
                    "ORDER BY b.id"
                )

            original_pins = pins()
            original_grants = grants()
            require(len(original_pins.splitlines()) == 2, "missing legacy Card pins")
            require(original_grants, "no legacy role bindings captured")
            new_env, new_origin = serving("candidate")
            # A crashed standalone Scribe must recover its own durable WAL.
            new_env["WYRD_BIFROST_DATA_DIR"] = old_env["WYRD_BIFROST_DATA_DIR"]
            (root / "candidate.toml").write_text("allow_requirement_writes = true\n")
            new_env["WYRD_CONFIG_PATH"] = str(root / "candidate.toml")
            run([str(candidate), "migrate"], new_env)
            require(pins() == original_pins, "legacy hashes or ownership changed")
            require(grants() == original_grants, "legacy role grants changed")
            sql(
                f"UPDATE wyrd.verifier_executions SET next_attempt_at = now() "
                f"WHERE execution_id = '{queued}'"
            )
            new, ready = start(
                str(candidate), new_env, new_origin, root / "candidate.log", processes
            )
            require(ready, "candidate failed to start")
            require(
                wait_status(queued, {"completed", "errored", "cancelled", "timed_out"})
                == "completed",
                "legacy queue did not recover",
            )
            for _ in range(30):
                status, recovered = request(
                    new_origin, token, f"/v1/verification/executions/{queued}"
                )
                if status == 200 and recovered.get("result"):
                    break
                time.sleep(1)
            require(
                status == 200
                and recovered.get("result", {}).get("outcome") == before["outcome"],
                "recovered legacy verdict or evidence changed",
            )
            status, after = execute(new_origin, legacy)
            require(
                status == 200 and after["outcome"] == before["outcome"],
                "legacy inline replay changed",
            )
            for execution in (before["execution_id"], queued, after["execution_id"]):
                require(
                    retained_inline(new_origin, execution) == retained,
                    "stored, recovered or replayed inline check or evidence changed",
                )
            print(
                "Legacy hashes, ownership, grants, retained checks, evidence and queue replay passed",
                flush=True,
            )

            rule = declare(
                new_origin,
                "Requirement",
                "rollout-rule",
                {"statement": "Answer is one."},
            )
            status, listing = request(new_origin, token, "/v1/cards?kind=Requirement")
            require(
                status == 200 and "rollout-rule" in json.dumps(listing),
                "candidate cannot list the new kind",
            )
            if args.legacy_client:
                # Exercise the actual baseline client's closed Card decoder.
                # Credentials stay in the subprocess environment.
                legacy_env = dict(env, WYRD_ACCESS_TOKEN=token, WYRD_SERVER_URL=new_origin)
                client = str(args.legacy_client.resolve(strict=True))
                control = subprocess.run(
                    [client, "list", "--kind", "Service", "--format", "json"],
                    env=legacy_env, capture_output=True, text=True, timeout=60, check=False,
                )
                require(control.returncode == 0, "legacy client cannot list ordinary Cards")
                mixed = subprocess.run(
                    [client, "list", "--format", "json", "--limit", "100"],
                    env=legacy_env, capture_output=True, text=True, timeout=60, check=False,
                )
                require(
                    mixed.returncode != 0 and "Requirement" in mixed.stderr,
                    "legacy client did not reject the mixed Card listing as expected",
                )
                print("Baseline CLI lists ordinary Cards and rejects mixed listings", flush=True)
            if args.legacy_python or args.legacy_python_path:
                require(args.legacy_python and args.legacy_python_path, "both legacy Python paths are required")
                legacy_env = dict(
                    env, WYRD_ACCESS_TOKEN=token, WYRD_SERVER_URL=new_origin,
                    PYTHONPATH=str(args.legacy_python_path.resolve(strict=True)),
                )
                probe = '''
from wyrd import Cards
cards = Cards()
cards.list(kind="Service")
try:
    cards.list(limit=100)
except Exception as error:
    if "Requirement" not in str(error):
        raise
else:
    raise RuntimeError("baseline SDK accepted an unknown Card kind")
'''
                run([str(args.legacy_python.absolute()), "-c", probe], legacy_env)
                print("Baseline Python SDK lists ordinary Cards and rejects mixed listings", flush=True)
            rule_ref = {
                "kind": "Requirement",
                "name": "rollout-rule",
                "version": "1.0.0",
                "uid": rule,
            }
            sets = []
            for index in range(100):
                name = f"rollout-set-{index}"
                uid = declare(
                    new_origin, "RequirementSet", name, {"members": [rule_ref]}
                )
                sets.append(
                    {
                        "kind": "RequirementSet",
                        "name": name,
                        "version": "1.0.0",
                        "uid": uid,
                    }
                )

            # Count the actual scoped Card lookup statements behind each HTTP
            # request. The resolver permits one set lookup and one member lookup.
            def resolve_with_budget(selected):
                log = root / "postgres.log"
                offset = log.stat().st_size
                status, manifest = request(
                    new_origin,
                    token,
                    "/v1/cards/requirements/resolve",
                    {"requirement_sets": selected, "requirements": [rule_ref]},
                )
                require(status == 200, f"resolution returned HTTP {status}")
                with log.open("rb") as statements:
                    statements.seek(offset)
                    sql_log = statements.read().decode(errors="replace")
                count = sql_log.count("WITH hit AS (SELECT c.card_uid FROM unnest(")
                require(count == 2, f"expected two scoped Card reads, observed {count}")
                rules = manifest["requirements"]
                require(
                    len(rules) == 1
                    and rules[0]["direct"]
                    and len(rules[0]["set_refs"]) == len(selected),
                    "resolution lost rule provenance",
                )
                return count

            small_reads = resolve_with_budget(sets[:1])
            large_reads = resolve_with_budget(sets)
            print(
                f"Resolver Card reads for 1 and 100 sets {small_reads}, {large_reads}",
                flush=True,
            )
            batch_verifier = declare(
                new_origin,
                "Verifier",
                "rollout-batch",
                {
                    "inputs": {"answer": {"type": "json"}},
                    "requirement_bindings": {
                        "requirement_sets": sets[:1],
                        "checks": [
                            {
                                "id": f"check-{index}",
                                "requirement": rule_ref,
                                "check": {
                                    "kind": "assert",
                                    "path": "inputs.answer",
                                    "operator": "equals",
                                    "expected": 1,
                                },
                            }
                            for index in range(100)
                        ],
                    },
                },
            )
            status, batch = execute(
                new_origin, dict(legacy, verifier_card_uid=batch_verifier)
            )
            require(
                status == 200 and len(batch["outcome"]["requirements"]) == 100,
                "batch verification failed",
            )
            history_path = "/v1/cards/requirements/history"
            for _ in range(30):
                status, history = request(
                    new_origin, token, history_path, {"rule": rule_ref, "limit": 100}
                )
                if status == 200 and len(history["entries"]) == 100:
                    break
                time.sleep(1)
            require(
                status == 200 and len(history["entries"]) == 100,
                "history was not published",
            )

            def history_with_budget(limit):
                log = root / "postgres.log"
                offset = log.stat().st_size
                status, page = request(
                    new_origin, token, history_path, {"rule": rule_ref, "limit": limit}
                )
                require(
                    status == 200 and len(page["entries"]) == limit,
                    "history page failed",
                )
                with log.open("rb") as statements:
                    statements.seek(offset)
                    sql_log = statements.read().decode(errors="replace")
                card_reads = sql_log.count(
                    "WITH hit AS (SELECT c.card_uid FROM unnest("
                )
                require(
                    card_reads == 1,
                    f"expected one history Card read, observed {card_reads}",
                )
                return captured_history_page(sql_log)

            history_with_budget(1)
            history_sql = history_with_budget(100)
            print(
                "History pages of 1 and 100 used one Card read and one page read each",
                flush=True,
            )
            other_rule = declare(
                new_origin,
                "Requirement",
                "rollout-other-rule",
                {"statement": "Other rule."},
            )
            tenant = str(
                uuid.UUID(
                    sql(
                        f"SELECT data_tenant_id FROM wyrd.cards WHERE card_uid = '{rule}'"
                    )
                )
            )
            # Populate unrelated history to exercise the real page query's index.
            sql(
                "INSERT INTO wyrd.requirement_history "
                "(data_tenant_id, execution_id, result_id, rule_uid, subject_uid, verifier_uid, "
                "block_id, item_index, iteration_index, entry) "
                f"SELECT data_tenant_id, gen_random_uuid(), gen_random_uuid(), '{other_rule}', "
                f"'{subject}', '{batch_verifier}', 'fixture', -1, -1, '{{}}'::jsonb "
                f"FROM wyrd.cards CROSS JOIN generate_series(1, 20000) WHERE card_uid = '{other_rule}'"
            )
            sql("ANALYZE wyrd.requirement_history; ANALYZE wyrd.cards")
            tenant_dsn = f"postgres://wyrd_tenant@127.0.0.1:{pg_port}/wyrd"
            explain = run(
                [
                    pg("psql"),
                    tenant_dsn,
                    "-qXAt",
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    f"BEGIN; SET LOCAL app.current_tenant = '{tenant}'; "
                    f"PREPARE history_page AS {history_sql}; "
                    f"EXPLAIN (FORMAT JSON) EXECUTE history_page('{rule}', NULL, true, '[]', "
                    "true, '[]', NULL, NULL, -1, -1, 101, NULL, NULL, NULL); ROLLBACK;",
                ],
                env,
            )
            require_indexed_history(
                json.loads(explain)[0]["Plan"], "requirement_history_rule_page"
            )
            print(
                "History plan uses the rule index over 20,000 unrelated entries",
                flush=True,
            )
            other_subject = declare(new_origin, "Service", "rollout-other-subject", {})
            sql(
                "INSERT INTO wyrd.requirement_history "
                "(data_tenant_id, execution_id, result_id, rule_uid, subject_uid, verifier_uid, "
                "block_id, item_index, iteration_index, entry) "
                f"SELECT data_tenant_id, gen_random_uuid(), gen_random_uuid(), '{rule}', "
                f"'{other_subject}', '{batch_verifier}', 'fixture', -1, -1, '{{}}'::jsonb "
                f"FROM wyrd.cards CROSS JOIN generate_series(1, 20000) WHERE card_uid = '{rule}'"
            )
            sql("ANALYZE wyrd.requirement_history")
            explain = run(
                [
                    pg("psql"),
                    tenant_dsn,
                    "-qXAt",
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    f"BEGIN; SET LOCAL app.current_tenant = '{tenant}'; "
                    f"PREPARE history_page AS {history_sql}; "
                    f"EXPLAIN (FORMAT JSON) EXECUTE history_page('{rule}', '{subject}', true, '[]', "
                    f"true, '[]', NULL, NULL, -1, -1, 101, 'Service', 'rollout-subject', '1.0.0'); ROLLBACK;",
                ],
                env,
            )
            require_indexed_history(
                json.loads(explain)[0]["Plan"], "requirement_history_subject_page"
            )
            print("Subject history plan uses the subject index", flush=True)
            bound = declare(
                new_origin,
                "Verifier",
                "rollout-bound",
                {
                    "inputs": {"answer": {"type": "json"}},
                    "requirements": [
                        {
                            "id": "answer",
                            "requirement": {
                                "kind": "Requirement",
                                "name": "rollout-rule",
                                "version": "1.0.0",
                                "uid": rule,
                            },
                            "check": {
                                "kind": "assert",
                                "path": "inputs.answer",
                                "operator": "equals",
                                "expected": 1,
                            },
                        }
                    ],
                },
            )
            modern = dict(legacy, verifier_card_uid=bound)
            status, result = execute(new_origin, modern)
            require(
                status == 200 and result["outcome"]["verdict"] == "passed",
                "candidate could not execute the bound verifier",
            )

            # A completion update can only begin after Scribe has acknowledged
            # the result. Hold that update in PostgreSQL, kill the server, and
            # abort the blocked transaction before allowing recovery to run.
            lock_key = 793014
            sql(
                "CREATE FUNCTION public.hold_test_completion() RETURNS trigger "
                "LANGUAGE plpgsql AS $$ BEGIN "
                f"PERFORM pg_advisory_xact_lock({lock_key}); RETURN NEW; END $$; "
                "CREATE TRIGGER hold_test_completion BEFORE UPDATE ON "
                "wyrd.verifier_executions FOR EACH ROW WHEN "
                "(NEW.status = 'completed' AND OLD.status <> 'completed') "
                "EXECUTE FUNCTION public.hold_test_completion()"
            )
            holder = subprocess.Popen(
                [pg("psql"), admin, "-qXAt", "-v", "ON_ERROR_STOP=1"],
                env=env,
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                text=True,
            )

            def wait_sql(query, expected, message):
                deadline = time.monotonic() + 45
                while time.monotonic() < deadline:
                    value = sql(query)
                    if value == expected:
                        return
                    time.sleep(0.1)
                raise RuntimeError(f"{message}, last value {value}")

            try:
                holder.stdin.write(f"SELECT pg_advisory_lock({lock_key});\n")
                holder.stdin.flush()
                wait_sql(
                    "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' "
                    f"AND objid = {lock_key} AND granted",
                    "1",
                    "completion lock was not acquired",
                )
                interrupted = enqueue(new_origin, modern)
                wait_sql(
                    "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' "
                    f"AND objid = {lock_key} AND NOT granted",
                    "1",
                    "completion did not reach the checkpoint after Scribe acknowledgement",
                )
                wait_sql(
                    "SELECT count(*) FROM wyrd.requirement_history "
                    f"WHERE execution_id = '{interrupted}'",
                    "1",
                    "acknowledged result did not reach the history index",
                )
                delivered = sql(
                    "SELECT result_id FROM wyrd.requirement_history "
                    f"WHERE execution_id = '{interrupted}'"
                )
                require(
                    sql(
                        "SELECT status FROM wyrd.verifier_executions "
                        f"WHERE execution_id = '{interrupted}'"
                    )
                    == "running",
                    "checkpoint committed before the crash",
                )
                stop(new)
                # A PostgreSQL backend can continue a statement after its
                # client dies. Abort it while it is still blocked.
                sql(
                    "SELECT pg_terminate_backend(pid) FROM pg_locks "
                    f"WHERE locktype = 'advisory' AND objid = {lock_key} AND NOT granted"
                )
            finally:
                holder.kill()
                holder.wait(timeout=20)
                sql(
                    "DROP TRIGGER hold_test_completion ON wyrd.verifier_executions; "
                    "DROP FUNCTION public.hold_test_completion()"
                )
            require(
                sql(
                    "SELECT status FROM wyrd.verifier_executions "
                    f"WHERE execution_id = '{interrupted}'"
                )
                == "running",
                "interrupted checkpoint unexpectedly committed",
            )
            sql(
                "UPDATE wyrd.verifier_executions SET lease_expires_at = now() - interval '1 second' "
                f"WHERE execution_id = '{interrupted}'"
            )
            new, ready = start(
                str(candidate),
                new_env,
                new_origin,
                root / "delivery-recovery.log",
                processes,
            )
            require(ready, "candidate failed to restart after the delivery crash")
            require(
                wait_status(
                    interrupted, {"completed", "errored", "cancelled", "timed_out"}
                )
                == "completed",
                "interrupted delivery did not recover",
            )
            require(
                sql(
                    "SELECT result_id FROM wyrd.verifier_executions "
                    f"WHERE execution_id = '{interrupted}'"
                )
                == delivered,
                "recovery changed the acknowledged result identity",
            )
            require(
                sql(
                    "SELECT count(*) FROM wyrd.requirement_history "
                    f"WHERE execution_id = '{interrupted}'"
                )
                == "1",
                "recovery duplicated the requirement occurrence",
            )
            print(
                "Crash after acknowledgement recovered one result and occurrence",
                flush=True,
            )

            hold_queue()
            modern_job = enqueue(new_origin, modern)
            stop(new, graceful=True)
            release_queue()

            old_env["WYRD_BIFROST_DATA_DIR"] = str(root / "bifrost-old-restart")
            old_again, ready = start(
                str(baseline),
                old_env,
                old_origin,
                root / "baseline-restart.log",
                processes,
            )
            if ready:
                status, listing = request(old_origin, token, "/v1/cards")
                require(
                    status != 200 or "Requirement" not in json.dumps(listing),
                    "old reader exposed an unsupported kind",
                )
                status, _ = request(old_origin, token, "/v1/cards?kind=Service")
                require(status == 200, "old reader cannot list legacy Services")
                status, _ = execute(old_origin, modern)
                require(status != 200, "old reader executed an unsupported verifier")
                sql(
                    f"UPDATE wyrd.verifier_executions SET next_attempt_at = now() "
                    f"WHERE execution_id = '{modern_job}'"
                )
                outcome = wait_status(
                    modern_job, {"completed", "errored", "cancelled", "timed_out"}
                )
                require(
                    outcome == "errored",
                    f"old worker settled unsupported work as {outcome}",
                )
                stop(old_again)
                print(
                    "Incompatible reader and worker refused new definitions", flush=True
                )
            else:
                log = (
                    (root / "baseline-restart.log").read_text(errors="replace").lower()
                )
                require(
                    "migration" in log or "schema" in log,
                    "baseline failed to restart for an unrelated reason",
                )
                print("Incompatible server refused startup after migration", flush=True)

            _, ready = start(
                str(candidate),
                new_env,
                new_origin,
                root / "forward-recovery.log",
                processes,
            )
            require(ready, "compatible server failed to restart")
            status, replay = execute(new_origin, modern)
            require(
                status == 200 and replay["outcome"]["verdict"] == "passed",
                "compatible forward recovery failed",
            )
            print("Compatible forward recovery passed", flush=True)
        finally:
            for process in reversed(processes):
                stop(process)
            if postgres_started:
                with suppress(Exception):
                    run(
                        [
                            pg("pg_ctl"),
                            "-D",
                            str(cluster),
                            "-m",
                            "immediate",
                            "-w",
                            "stop",
                        ],
                        env,
                    )


if __name__ == "__main__":
    main()
