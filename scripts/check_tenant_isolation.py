#!/usr/bin/env python3
"""Tenant-isolation code-shape checks.

Postgres readiness (`OperatorPool::verify_tenant_isolation`, `verify_serving_roles`)
and the `pg_migration` tests prove RLS policies and role attributes against the
live catalog. This script guards what the database cannot see: that query and
server code reach tenant tables only through `TenantConn`, and that raw pools
and transactions never leak past their owners.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

WYRD_QUERIES = ROOT / "crates/wyrd/wyrd-sql/src/queries"
VALA_QUERIES = ROOT / "crates/vala/vala-sql/src/queries"
WYRD_SERVER_DIRS = sorted((ROOT / "crates/wyrd").glob("wyrd-server*/src"))
SQL_CRATES = [
    ROOT / "crates/wyrd/wyrd-sql",
    ROOT / "crates/vala/vala-sql",
]

# Vala query modules that perform narrow cross-tenant maintenance work through
# the OperatorPool (the operator session). The Forge active-table roster
# deliberately inventories active tenant registrations, and the Forge leader
# term has no tenant column. Both are operator-only surfaces, so their
# isolation boundary is the operator_access policy rather than tenant-scoped
# RLS. Must take OperatorPool.
VALA_OPERATOR_ALLOWLIST = {
    # Cross-tenant active Bifrost roster used only by the Forge scheduler.
    "crates/vala/vala-sql/src/queries/forge_catalog_operator.rs",
    # Singleton Forge leader term in `vala.forge_scheduler_state` (no tenant column).
    "crates/vala/vala-sql/src/queries/forge_leader.rs",
}

# Cohesive owners that intentionally expose both cross-tenant OperatorPool
# coordination and TenantConn lifecycle/audit methods. Operator workflows may
# use a dependency-owning handle; tenant workflows still take TenantConn.
VALA_MIXED_EXECUTOR_ALLOWLIST = {
    "crates/vala/vala-sql/src/queries/forge_tasks.rs",
    # Forge operation state: tenant-scoped state reads take a TenantConn, while
    # the prepare/settle/reset lifecycle runs as one fenced operator
    # transaction that must lock the table's maintenance-authority row.
    "crates/vala/vala-sql/src/queries/forge_operations.rs",
    # Usage custody: the background projector claims and resolves deliveries
    # across tenants on the operator pool, binding each tenant explicitly,
    # while a tenant's own freshness read takes its TenantConn.
    "crates/vala/vala-sql/src/queries/usage.rs",
}

# Cohesive owners whose capability structs *hold* the caller's `TenantConn`
# borrow for the lifetime of a multi-statement workflow, instead of taking one
# per call. The isolation property is unchanged and in fact tighter: every
# statement such a method issues runs on a tenant-scoped RLS connection the
# struct cannot outlive, and the borrow keeps the whole workflow inside one
# tenant transaction. Entries must satisfy the shape rule below: every public
# async fn is either a method of a struct owning a `TenantConn` field, or a
# free function taking `OperatorPool` for the bounded read-only cross-tenant
# recovery enumeration. Every other tenant-query rule still runs unchanged.
VALA_TENANT_CONN_OWNER_ALLOWLIST = {
    "crates/vala/vala-sql/src/queries/oracle_reader_authority.rs",
}

# Owners whose one statement binds its own tenant for RLS inside the SQL
# function it calls, so it runs as a single autocommit round trip on a plain
# request-role connection with no transaction around it. A bound transaction
# would add `BEGIN`/`SET LOCAL`/`COMMIT` round trips to the hottest per-request
# reads: the Oracle cut and a direct verification's target. Each entry names
# the file and the exact struct; the struct must own a `PgConnection` and a
# `DataTenantId`, and only its own methods are exempt.
STATEMENT_TENANT_OWNERS = {
    "crates/vala/vala-sql/src/queries/oracle_reader_authority.rs": "OracleTableCuts",
    "crates/wyrd/wyrd-sql/src/queries/verification_target.rs": "VerificationTargets",
}


RAW_QUERY_ALLOWLIST_MARKERS = [
    "Dynamic query is intentional",
    "raw-query grep allowlist",
    "SQLx offline bundle",
]

TENANT_QUERY_EXCEPTION_MARKER = "tenant-isolation: cross-tenant OperatorPool"

# The server's Postgres composition owner; the only server file that may name
# a raw pool (it wraps `WyrdPostgres`/`ValaPostgres` and closes their pools).
SERVER_POOL_ALLOWLIST_PREFIXES = ("crates/wyrd/wyrd-server-foundation/src/postgres.rs",)

# Production query and auth code whose SQL capabilities are restricted to
# `TenantConn` and `OperatorPool` (agent-rules: raw `PgPool` is banned from
# library signatures and fields). `WyrdPostgres` remains the connection owner
# these callers acquire `tenant_conn`/`resolve_tenant_slug` from; the raw pool
# never leaves it. `WyrdPostgres::from_pools` is compiled only behind
# test-support, so construction is the compiler's job; this guards where pools
# are *propagated*.
SQL_CAPABILITY_DIRS = (
    "crates/wyrd/wyrd-sql/src/queries/",
    "crates/vala/vala-sql/src/queries/",
    "crates/wyrd/wyrd-auth/src/",
    "crates/wyrd/wyrd-server-auth/src/",
    "crates/wyrd/wyrd-server-http/src/",
    "crates/wyrd/wyrd-server-platform/src/auth/",
    "crates/wyrd/wyrd-server/src/boot/",
    # The canonical audit append: standalone forms acquire through `ValaPostgres`.
    "crates/wyrd/wyrd-server-outbox/src/",
)
RAW_POOL_PATTERN = r"\bPgPool\b|\.(app|vala)_pool\s*\(\s*\)"


def main() -> int:
    failures: list[str] = []

    check_query_modules(failures)
    check_server_pool_usage(failures)
    check_sql_capability_signatures(failures)
    check_platform_capability_boundary(failures)
    check_sql_source_hygiene(failures)

    if failures:
        print("tenant isolation check failed:", file=sys.stderr)
        for failure in failures:
            print(f"- {failure}", file=sys.stderr)
        return 1

    print("tenant isolation check passed")
    return 0


def check_query_modules(failures: list[str]) -> None:
    check_wyrd_query_modules(failures)
    check_vala_query_modules(failures)


def check_wyrd_query_modules(failures: list[str]) -> None:
    for path in rust_files(WYRD_QUERIES):
        relative = rel(path)
        body = production_source(path.read_text())
        code = strip_line_comments(body)
        is_platform = "/platform/" in relative
        is_admin = "/storage/admin/" in relative

        if is_platform:
            if references_tenant_schema(code):
                failures.append(f"{relative}: platform query module references tenant schema")
            if has_public_async_fn(code) and not has_platform_executor(code):
                failures.append(
                    f"{relative}: platform public async fn must take OperatorPool or TenantConn"
                )
            continue

        if is_admin:
            if has_public_async_fn(code) and not has_platform_executor(code):
                failures.append(
                    f"{relative}: admin public async fn must take OperatorPool or TenantConn"
                )
            continue

        if relative in STATEMENT_TENANT_OWNERS:
            check_statement_tenant_owner(relative, body, code, failures)
            continue

        check_tenant_query_file(relative, body, code, failures)


def check_statement_tenant_owner(
    relative: str, body: str, code: str, failures: list[str]
) -> None:
    """Check a module whose owner binds its tenant inside its one statement.

    Its public async fns must be methods of the allowlisted struct (or take a
    `TenantConn`/`OperatorPool`), and every other tenant-query rule runs with
    the statement's explicit tenant predicate in place of a `TenantConn`.
    """
    for fn_name in tenant_conn_owner_violations(code, STATEMENT_TENANT_OWNERS[relative]):
        failures.append(
            f"{relative}: public async fn {fn_name} must take &mut TenantConn<'_>, "
            "take an OperatorPool, or be a method of the struct owning its statement tenant"
        )
    check_tenant_query_file(
        relative, body, code, failures, exempt_tenant_conn_param=True, statement_tenant=True
    )


def check_vala_query_modules(failures: list[str]) -> None:
    for path in rust_files(VALA_QUERIES):
        relative = rel(path)
        body = production_source(path.read_text())
        code = strip_line_comments(body)

        if relative in VALA_OPERATOR_ALLOWLIST:
            # A struct-centred owner holds its OperatorPool as a field, so its
            # methods take `&self` instead of a pool parameter.
            owns_operator_pool = re.search(
                r"struct\s+\w+\s*\{[^}]*\bOperatorPool\b", code, re.DOTALL
            ) is not None
            for fn_name, params in public_async_fns(code):
                if not has_platform_executor(params) and not (
                    owns_operator_pool and "&self" in params
                ):
                    failures.append(
                        f"{relative}: operator public async fn {fn_name} must take PgPool or OperatorPool, or be a method of an OperatorPool-owning struct"
                    )
            continue

        if relative in VALA_MIXED_EXECUTOR_ALLOWLIST:
            owns_operator_pool = (
                re.search(r"struct\s+\w+\s*\{[^}]*\bOperatorPool\b", code, re.DOTALL)
                is not None
            )
            for fn_name, params in public_async_fns(code):
                if (
                    "OperatorPool" not in params
                    and "TenantConn<'_" not in params
                    and "TenantConn < '_" not in params
                    and not (owns_operator_pool and "&self" in params)
                ):
                    failures.append(
                        f"{relative}: mixed-executor public async fn {fn_name} must use an OperatorPool-owning self or take OperatorPool/TenantConn"
                    )
            continue

        if relative in VALA_TENANT_CONN_OWNER_ALLOWLIST:
            for fn_name in tenant_conn_owner_violations(
                code, STATEMENT_TENANT_OWNERS.get(relative)
            ):
                failures.append(
                    f"{relative}: public async fn {fn_name} must take &mut TenantConn<'_>, "
                    "take an OperatorPool, or be a method of the struct owning a TenantConn"
                )
            check_tenant_query_file(
                relative,
                body,
                code,
                failures,
                exempt_tenant_conn_param=True,
            )
            continue

        check_tenant_query_file(relative, body, code, failures)


def check_tenant_query_file(
    relative: str,
    body: str,
    code: str,
    failures: list[str],
    *,
    exempt_tenant_conn_param: bool = False,
    statement_tenant: bool = False,
) -> None:
    """Run every tenant-query SQL rule against one module.

    `exempt_tenant_conn_param` suppresses only the one rule a `TenantConn`-owning
    capability legitimately replaces with its own shape guarantee (see
    `VALA_TENANT_CONN_OWNER_ALLOWLIST`): its public async fns are methods of a
    struct holding the caller's `TenantConn` rather than `TenantConn` takers, so
    the module proves its RLS boundary with an explicit tenant predicate on every
    statement instead. Every other rule — the raw-`PgPool`/`Transaction`
    prohibition, the self-opened-transaction prohibition, the tenant-predicate
    requirement, and the raw-query justification — still runs unchanged.
    """
    if re.search(r"&\s*PgPool\b|\bPgPool\s*,|Transaction\s*<\s*'_", code):
        failures.append(f"{relative}: tenant query module must not take raw PgPool/Transaction")
    if re.search(r"\.begin\s*\(", code):
        failures.append(f"{relative}: tenant query module must not open transactions")

    if exempt_tenant_conn_param:
        # The capability's own shape rule already proved every public async fn
        # is a method of a tenant-owning or TenantConn-owning struct, so the
        # RLS boundary is re-established by an explicit tenant predicate on
        # every statement instead of by a threaded TenantConn parameter.
        # A statement owner's SQL function applies the predicate itself, so the
        # module must instead bind its owned tenant as the statement's argument.
        if statement_tenant:
            if not re.search(r"\.bind\(\s*self\.data_tenant_id\b", code):
                failures.append(f"{relative}: statement owner must bind self.data_tenant_id")
        elif references_tenant_schema(code) and not (
            re.search(r"data_tenant_id\s*=\s*\$", code)
            or re.search(r"wyrd\.current_tenant\(\)", code)
        ):
            failures.append(f"{relative}: tenant table query is missing data_tenant_id predicate")
    else:
        for fn_name, params in public_async_fns(code):
            if "TenantConn<'_" not in params and "TenantConn < '_" not in params:
                if has_tenant_query_exception(body, fn_name) and re.search(
                    r"&\s*OperatorPool\b", params
                ):
                    continue
                failures.append(
                    f"{relative}: public async fn {fn_name} must take &mut TenantConn<'_>"
                )

        if references_tenant_schema(code) and not re.search(r"TenantConn\s*<'_", code):
            failures.append(f"{relative}: tenant table query must use TenantConn under FORCE RLS")

    if re.search(r"sqlx::query(?:_as|_scalar)?\s*\(", code) and not has_raw_query_marker(body):
        failures.append(f"{relative}: raw sqlx::query* requires an explicit justification comment")


def check_server_pool_usage(failures: list[str]) -> None:
    for server_dir in WYRD_SERVER_DIRS:
        for path in rust_files(server_dir):
            relative = rel(path)
            code = strip_line_comments(production_source(path.read_text()))
            if is_server_pool_allowlisted(relative):
                continue
            if re.search(r"&\s*PgPool\b|\bPgPool\s*,", code) and references_tenant_schema(code):
                failures.append(
                    f"{relative}: tenant-scoped server code must use TenantConn, not raw PgPool"
                )


def check_sql_capability_signatures(failures: list[str]) -> None:
    """Forbid raw-pool capability in production query and auth code.

    A raw `PgPool` in a signature or field lets its holder open a transaction
    for any tenant, or run pre-tenant SQL on the RLS app role, bypassing the
    `TenantConn`/`OperatorPool` boundary. Borrowing `app_pool()` is the same
    capability at the call site.
    """
    for directory in SQL_CAPABILITY_DIRS:
        for path in rust_files(ROOT / directory):
            code = strip_line_comments(production_source(path.read_text()))
            if re.search(RAW_POOL_PATTERN, code):
                failures.append(
                    f"{rel(path)}: production query/auth code must take TenantConn or "
                    "OperatorPool, not a raw PgPool"
                )


def check_sql_source_hygiene(failures: list[str]) -> None:
    combined_sql_paths = [*SQL_CRATES]
    forbidden_patterns = {
        "raw transaction control": r"\bBEGIN;|\bCOMMIT;|\bSAVEPOINT\s+",
        "bare tenant table reference": r"\bFROM\s+(auth_|registry_|audit_|drift_)",
    }
    for label, pattern in forbidden_patterns.items():
        for path in source_files(combined_sql_paths):
            text = path.read_text(errors="ignore")
            if re.search(pattern, strip_line_comments(text), re.IGNORECASE):
                failures.append(f"{rel(path)}: {label}")

    for path in rust_files(WYRD_QUERIES):
        text = production_source(path.read_text())
        code = strip_line_comments(text)
        if re.search(r"sqlx::query\s*\(", code) and not has_raw_query_marker(text):
            failures.append(
                f"{rel(path)}: use query macros or document the runtime query exception"
            )
    for path in rust_files(VALA_QUERIES):
        text = production_source(path.read_text())
        code = strip_line_comments(text)
        if re.search(r"sqlx::query\s*\(", code) and not has_raw_query_marker(text):
            failures.append(
                f"{rel(path)}: use query macros or document the runtime query exception"
            )


def strip_line_comments(text: str) -> str:
    return "\n".join(line.split("//", 1)[0] for line in text.splitlines())


def production_source(text: str) -> str:
    """Return text with the in-file `#[cfg(test)] mod ...` block removed."""
    return text.split("\n#[cfg(test)]", 1)[0]


def references_tenant_schema(code: str) -> bool:
    return (
        re.search(
            r"\b(?:FROM|JOIN|INTO|UPDATE|DELETE\s+FROM)\s+(?:wyrd|vala)\.",
            code,
            re.IGNORECASE,
        )
        is not None
    )


def has_public_async_fn(code: str) -> bool:
    return bool(public_async_fns(code))


def public_async_fns(code: str) -> list[tuple[str, str]]:
    return [(name, params) for name, params, _ in _public_async_fn_sites(code)]


PUBLIC_ASYNC_FN_RE = re.compile(
    r"pub\s+async\s+fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*\(([^)]*)\)",
    re.DOTALL,
)

TENANT_CONN_FIELD_RE = re.compile(r"&\s*'\w+\s+mut\s+TenantConn\b")

STRUCT_RE = re.compile(r"\bstruct\s+([A-Za-z_][A-Za-z0-9_]*)")

IMPL_RE = re.compile(r"\bimpl\b")


def _public_async_fn_sites(code: str) -> list[tuple[str, str, int]]:
    """Return every public async fn as `(name, parameter text, offset)`."""
    return [
        (match.group(1), match.group(2), match.start())
        for match in PUBLIC_ASYNC_FN_RE.finditer(code)
    ]


def _matching_brace(code: str, opening: int) -> int | None:
    """Return the index of the `}` closing the `{` at `opening`, if balanced.

    Only brace depth is tracked. Callers pass comment-stripped Rust, and a
    brace inside a string literal is rare enough in query modules that the
    depth scan stays the simplest thing that answers "which block encloses
    this offset" without adding a parser dependency.
    """
    depth = 0
    for index in range(opening, len(code)):
        char = code[index]
        if char == "{":
            depth += 1
        elif char == "}":
            depth -= 1
            if depth == 0:
                return index
    return None


def _impl_type_name(header: str) -> str | None:
    """Reduce one `impl` header to the concrete type the block belongs to.

    `impl<'a> Trait for Owner<'a>` and `impl<'a> Owner<'a>` both resolve to
    `Owner`, because the receiver's authority comes from the type the methods
    are attached to, never from the trait they satisfy.
    """
    header = re.split(r"\bwhere\b", header, maxsplit=1)[0]
    if " for " in header:
        header = header.rsplit(" for ", 1)[1]
    else:
        header = re.sub(r"^\s*<[^>]*>", "", header)
    header = header.strip().lstrip("&").strip()
    header = re.sub(r"<.*$", "", header).strip()
    name = header.rsplit("::", 1)[-1].strip()
    return name or None


def _impl_blocks(code: str) -> list[tuple[str, int, int]]:
    """Return `(type name, body start, body end)` for every `impl` block.

    A `-> impl Trait` return position is skipped: its "header" would run past
    a parenthesis or semicolon before any block brace, which no real `impl`
    item does.
    """
    blocks: list[tuple[str, int, int]] = []
    for match in IMPL_RE.finditer(code):
        opening = code.find("{", match.end())
        if opening == -1:
            continue
        header = code[match.end() : opening]
        if any(token in header for token in "();="):
            continue
        closing = _matching_brace(code, opening)
        if closing is None:
            continue
        name = _impl_type_name(header)
        if name:
            blocks.append((name, opening, closing))
    return blocks


def _enclosing_impl_type(blocks: list[tuple[str, int, int]], offset: int) -> str | None:
    """Return the innermost `impl` type whose body contains `offset`."""
    best: tuple[str, int] | None = None
    for name, start, end in blocks:
        if start < offset < end and (best is None or start > best[1]):
            best = (name, start)
    return best[0] if best else None


def structs_owning_tenant_conn(code: str) -> set[str]:
    """Return every concrete struct that owns a borrowed `TenantConn` field.

    Ownership is what makes a `self` receiver proof of tenant scope: every
    statement such a method issues runs on the caller's RLS-bound connection.
    Both brace and tuple struct bodies are read, and the body is bounded by
    the struct's own terminator so an unrelated later struct cannot lend it a
    field it does not have.
    """
    owners: set[str] = set()
    for match in STRUCT_RE.finditer(code):
        opening = code.find("{", match.end())
        semicolon = code.find(";", match.end())
        if opening != -1 and (semicolon == -1 or opening < semicolon):
            closing = _matching_brace(code, opening)
            body = code[opening : closing if closing is not None else len(code)]
        elif semicolon != -1:
            body = code[match.end() : semicolon]
        else:
            continue
        if TENANT_CONN_FIELD_RE.search(body):
            owners.add(match.group(1))
    return owners


def tenant_conn_owner_violations(code: str, statement_owner: str | None = None) -> list[str]:
    """Return public async fns in `code` that prove no tenant-scoped authority.

    A function passes on one of three exact grounds: it takes a
    `&mut TenantConn<'_>`, it takes an `OperatorPool` for bounded read-only
    cross-tenant work, or it is a method of the very struct that owns the
    connection. The last ground is receiver-exact on purpose — an unrelated
    struct's `&self` in the same module is not evidence of anything.
    `statement_owner` names the one struct in `STATEMENT_TENANT_OWNERS`
    whose methods also pass, and only while it owns a `PgConnection` and the
    `DataTenantId` its statement binds.
    """
    owners = structs_owning_tenant_conn(code)
    if statement_owner is not None and owns_statement_tenant(code, statement_owner):
        owners.add(statement_owner)
    blocks = _impl_blocks(code)
    violations: list[str] = []
    for name, params, offset in _public_async_fn_sites(code):
        if "TenantConn<'_" in params or "TenantConn < '_" in params or "OperatorPool" in params:
            continue
        if "self" in params and _enclosing_impl_type(blocks, offset) in owners:
            continue
        violations.append(name)
    return violations


def owns_statement_tenant(code: str, struct_name: str) -> bool:
    """Return whether `struct_name` owns a `PgConnection` and a `DataTenantId`."""
    match = re.search(rf"\bstruct\s+{re.escape(struct_name)}\b[^{{;]*\{{", code)
    if match is None:
        return False
    closing = _matching_brace(code, match.end() - 1)
    body = code[match.end() : closing if closing is not None else len(code)]
    return (
        re.search(r"&\s*'\w+\s+mut\s+sqlx::PgConnection\b", body) is not None
        and re.search(r":\s*DataTenantId\b", body) is not None
    )


def has_platform_executor(code: str) -> bool:
    return re.search(r"&\s*mut\s+TenantConn\s*<\s*'_|&\s*OperatorPool\b", code) is not None


# A raw `sqlx::Transaction` is unrestricted SQL capability. Platform query
# modules and the platform server components that call them commit an audited
# allowance and its effect in one transaction, so they need a *bounded*
# transaction — `TenantConn`, which carries the tenant key the canonical audit
# append names — not a portable one any caller can issue arbitrary statements
# on.
RAW_TRANSACTION_PATTERN = r"\bTransaction\s*<\s*'"

# A connection pool is the same unrestricted capability one step earlier: a
# holder can open a transaction against any tenant it names, at any time, for
# any reason. Pool composition belongs to boot and to the route boundary that
# already resolves the caller's tenant; the platform workflow owners below it
# take the acquired `TenantConn` and the `OperatorPool` their platform rows
# need, and nothing wider. Scoped to the server components; the platform query
# modules are covered by `check_sql_capability_signatures`.
BROAD_POOL_PATTERN = r"\bWyrdPostgres\b|\bPgPool\b"

PLATFORM_SERVER_DIRS = (
    "crates/wyrd/wyrd-server-platform/src/platform/",
    "crates/wyrd/wyrd-server/src/boot/init.rs",
)


def check_platform_capability_boundary(failures: list[str]) -> None:
    """Forbid unbounded SQL capability in the platform query/server surface.

    Two shapes of the same violation: a raw SQLx transaction type, and a
    connection pool a workflow owner could acquire one from. Both are checked
    over the platform query modules and the platform server components, whose
    only permitted SQL capabilities are `TenantConn` and `OperatorPool`.
    """
    scanned = [
        *rust_files(WYRD_QUERIES / "platform"),
        *(
            path
            for server_dir in WYRD_SERVER_DIRS
            for path in rust_files(server_dir)
            if rel(path).startswith(PLATFORM_SERVER_DIRS)
        ),
    ]
    for path in scanned:
        code = strip_line_comments(production_source(path.read_text()))
        if re.search(RAW_TRANSACTION_PATTERN, code):
            failures.append(
                f"{rel(path)}: platform code must take TenantConn, not a raw SQLx Transaction"
            )
        if rel(path).startswith(PLATFORM_SERVER_DIRS) and re.search(BROAD_POOL_PATTERN, code):
            failures.append(
                f"{rel(path)}: platform code must take TenantConn or OperatorPool, "
                "not a connection pool it can acquire arbitrary tenant transactions from"
            )


def has_raw_query_marker(body: str) -> bool:
    return any(marker in body for marker in RAW_QUERY_ALLOWLIST_MARKERS)


def has_tenant_query_exception(body: str, fn_name: str) -> bool:
    marker = re.escape(TENANT_QUERY_EXCEPTION_MARKER)
    return (
        re.search(
            rf"^\s*//\s*{marker}[^\n]*\n\s*pub\s+async\s+fn\s+{re.escape(fn_name)}\s*\(",
            body,
            re.MULTILINE,
        )
        is not None
    )


def rust_files(path: Path) -> list[Path]:
    if not path.exists():
        return []
    return sorted(path.rglob("*.rs"))


def source_files(paths: list[Path]) -> list[Path]:
    files: list[Path] = []
    for path in paths:
        if path.is_file():
            files.append(path)
            continue
        if not path.exists():
            continue
        files.extend(
            file
            for file in path.rglob("*")
            if file.is_file()
            and file.suffix in {".rs", ".sql", ".toml"}
            and "/target/" not in file.as_posix()
        )
    return sorted(files)


def is_server_pool_allowlisted(relative: str) -> bool:
    return relative.startswith(SERVER_POOL_ALLOWLIST_PREFIXES)


def rel(path: Path) -> str:
    return path.resolve().relative_to(ROOT).as_posix()


if __name__ == "__main__":
    sys.exit(main())
