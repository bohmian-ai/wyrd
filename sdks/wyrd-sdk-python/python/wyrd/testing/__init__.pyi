import os
from typing import Any, Literal

MIN_SCRIBE_OUTBOX_CAPACITY: int

class WyrdTestServer:
    """Wyrd in-process test server context manager (testing feature only).

    Journeys steer the server through exactly six test controls, each backed
    by the production code path: ``flush_bifrost``, ``wait_for_baseline``,
    ``make_binding_due``, ``hold_publications``, and, for contended process
    memory, ``occupy_hosted_memory`` and ``wait_for_hosted_waiters``. One
    more, ``remove_settled_execution_row``, stands in for cleanup of terminal
    coordination state, which no production owner performs yet. Keys
    that need Roles come from the credential fixtures, which stand in for the
    operator who grants Roles in a deployment: ``bootstrap_service``,
    ``bootstrap_service_in_tenant``, and ``credential_registered_service``.
    Accounts without added Roles come from ``wyrd.auth.Principals``. The
    remaining members start or address the server.

    Starts a real Wyrd server bound to a loopback TCP socket backed by an
    embedded Postgres fixture. Use as a context manager; ``bootstrap_service``
    is only valid inside the ``with`` block.

    When ``mutate_env=True`` (default), the context manager sets
    ``WYRD_SERVER_URL``, ``WYRD_GRPC_URL``, and ``WYRD_API_KEY`` in the process
    environment for the duration of the block and restores original values (or
    removes them) on exit. Use ``mutate_env=False`` when running parallel test
    suites that manage these vars externally.

    ``verification_runtime=True`` composes the verification runtime, so Drift
    baselines fit and verification runs execute in the background.
    ``provider_base_url``, when set, makes the gateway dispatch over HTTP with
    every built-in adapter pointed at that local mock upstream (``OpenAI`` under
    ``/v1``); operator credential bindings read ``WYRD_TEST_GATEWAY_PROVIDER_KEY``.

    ``live_providers`` instead points every built-in adapter at its real
    provider endpoint, which only the opt-in live smoke lane asks for. It
    cannot be combined with ``provider_base_url``.

    ``access_ttl_seconds`` mints access tokens of that lifetime, verified with
    no clock-skew allowance, so a journey can outlive its first token.

    ``scribe_outbox_capacity`` replaces the Scribe outbox capacity in items,
    so a journey can fill verification staging with a few calls.

    ``github`` configures the deployment's GitHub App against a
    ``GithubAppMock``; without it the server has no GitHub App.
    ``verify_timeout_seconds`` ends each direct verification that long after
    its arrival, so a journey can reach the deadline quickly.
    """

    def __init__(
        self,
        mutate_env: bool = True,
        verification_runtime: bool = False,
        provider_base_url: str | None = None,
        live_providers: bool = False,
        access_ttl_seconds: int | None = None,
        scribe_outbox_capacity: int | None = None,
        github: GithubAppMock | None = None,
        verify_timeout_seconds: float | None = None,
    ) -> None:
        """Create an unstarted server; entering the ``with`` block boots it.

        Args:
            mutate_env: when true, entering sets ``WYRD_SERVER_URL``,
                ``WYRD_GRPC_URL``, and ``WYRD_API_KEY`` for the block and
                exiting restores the original values (or removes them). Pass
                false for parallel suites that manage these variables.
            verification_runtime: true composes the verification runtime, so
                Drift baselines fit and verification runs execute in the
                background.
            provider_base_url: an absolute URL that every built-in gateway
                adapter targets as a local mock upstream (``OpenAI`` under
                ``/v1``); operator credential bindings read
                ``WYRD_TEST_GATEWAY_PROVIDER_KEY``, so Verifier agent checks
                reach it through the gateway. Omitted, the gateway reaches no
                provider unless ``live_providers`` is set.
            live_providers: true points every built-in adapter at its real
                provider endpoint, for the opt-in live smoke lane only.
            access_ttl_seconds: the access-token lifetime in seconds, verified
                with no clock-skew allowance; omitted keeps the production
                lifetime.
            scribe_outbox_capacity: the Scribe outbox capacity in items;
                omitted keeps the production capacity.
            github: the GitHub mock the deployment's GitHub App is configured
                against, with this server's bound address as its public URL;
                omitted configures no GitHub App.
            verify_timeout_seconds: the direct verification deadline from
                arrival; omitted keeps the production deadline.

        Raises:
            WyrdError: ``WYRD_TESTING_500_HARNESS_START`` when
                ``provider_base_url`` is not an absolute URL or is combined
                with ``live_providers``.

        """
        ...

    def occupy_hosted_memory(self, leave: int) -> HeldMemory:
        """Hold all process memory available now but ``leave`` bytes.

        The hold is charged to Verification, so while held a hosted
        verification waits for memory when the hold keeps Verification over
        its contended share, and one whose request bytes do not fit is
        refused as retryable ``503``.

        Args:
            leave: Bytes left free.

        Returns:
            The hold; leaving its ``with`` block or calling ``release``
            returns the memory.

        Raises:
            WyrdError: The harness error outside the context manager or when
                the server hosts no Verifiers.
        """
        ...

    def wait_for_hosted_waiters(self, count: int, timeout: float) -> None:
        """Return once exactly ``count`` hosted operations wait for memory.

        Args:
            count: The awaited number of operations parked for process
                memory, such as behind ``occupy_hosted_memory``.
            timeout: The longest wait, in seconds.

        Raises:
            WyrdError: The harness error when ``timeout`` elapses first, with
                the last observed count, for a negative or non-finite
                ``timeout``, outside the context manager, or when the server
                hosts no Verifiers.
        """
        ...

    def tenant_admin_key(self) -> str:
        """Issue a key for the tenant's unbound administrator, the key ``wyrd setup`` prints.

        Returns:
            A new API key of the administrator, which is bound to no Card.

        Raises:
            WyrdError: The harness error outside the context manager.
        """
        ...

    def access_token(self) -> str:
        """Exchange the harness API key for a Wyrd access token.

        Lets a test hand an unmodified OTLP exporter or provider SDK the token
        it needs.

        Returns:
            A bearer access token for the harness's ``admin`` service.

        Raises:
            WyrdError: The harness error outside the context manager, or the
                exchange route's refusal of the key.
        """
        ...

    def project_usage(self) -> None:
        """Publish every accepted row and record its usage, so a following usage read reports it.

        Runs the server's usage projector, which otherwise runs every minute,
        until every published summary is recorded.

        Raises:
            WyrdError: Outside the context manager, when the rows cannot
                publish, or when a summary is still unrecorded after the
                harness bound.
        """
        ...

    def flush_bifrost(self, to: Literal["memtable", "staged", "published"] = "published") -> None:
        """Move every accepted Bifrost row as far as ``to``, then confirm it is there.

        ``published`` publishes every row as a hot object. ``staged`` freezes
        every row into a staged run and publishes nothing. ``memtable`` only
        waits until the server's background writes reach Scribe, so every row
        is still in the writable memtable. For ``staged`` and ``memtable`` the
        harness refuses a state other than the one asked for, so a query that
        follows really reads that state. Every step is bounded: a Scribe that
        cannot settle raises instead of blocking the interpreter thread forever.

        Args:
            to: Where the next query reads the rows from.

        Raises:
            WyrdError: Outside the context manager, for an unknown ``to``, when
                the rows are not in the requested state, when the Scribe cannot
                commit its buffered rows, or when a step does not settle within
                the harness bound.
        """
        ...
    def __enter__(self) -> WyrdTestServer: ...
    def __exit__(self, exc_type: object, exc_value: object, traceback: object) -> bool: ...
    @property
    def base_url(self) -> str:
        """Base HTTP URL of the bound server (``http://127.0.0.1:<port>``)."""
        ...

    @property
    def grpc_url(self) -> str:
        """gRPC endpoint of the bound server, for a client of a ``mutate_env=False`` server."""
        ...

    @property
    def api_key(self) -> str:
        """The ``admin`` service API key bootstrapped on entry."""
        ...

    @property
    def tenant_id(self) -> str:
        """Fixture tenant UUID string."""
        ...

    @property
    def tenant_slug(self) -> str:
        """Fixture tenant slug, the tenant a ``GithubBrowser`` signs in to."""
        ...

    def bootstrap_user(self, roles: list[str], name: str) -> str:
        """Sign in a fixture-tenant user holding identity-provider ``roles``.

        Args:
            roles: Role names recorded as the identity provider's, as a login
                records them.
            name: the user's name; the email is ``<name>@test.wyrd``.

        Returns:
            The user's principal id.

        Raises:
            WyrdError: Outside the context manager, or when bootstrap fails.

        """
        ...

    def bootstrap_user_key(
        self, roles: list[str], name: str, ceiling: list[str]
    ) -> tuple[str, str]:
        """Create a local User holding ``roles`` and one of their own keys.

        The User signs in with a password and creates the key through the
        production routes, as Settings does.

        Args:
            roles: built-in Role names the User holds.
            name: the User's username.
            ceiling: the key's permission ceiling.

        Returns:
            The User's principal id and the key.

        Raises:
            WyrdError: Outside the context manager, or when a route refuses.

        """
        ...

    def bootstrap_password_user_key(
        self, roles: list[str], name: str, ceiling: list[str]
    ) -> tuple[str, str, str]:
        """Create a local password User holding ``roles`` and a personal key.

        Args:
            roles: built-in Role names the User holds.
            name: the User's username.
            ceiling: the personal key's permission ceiling.

        Returns:
            The User's principal id, password, and personal API key.

        Raises:
            WyrdError: Outside the context manager, or when a route refuses.

        """
        ...

    def bootstrap_password_user_key_in_tenant(
        self, tenant_id: str, slug: str, roles: list[str], name: str, ceiling: list[str]
    ) -> tuple[str, str, str]:
        """Create a local password User in ``tenant_id`` (route ``slug``) and a personal key.

        Args:
            tenant_id: the target tenant's identifier.
            slug: the target tenant's route slug.
            roles: built-in Role names the User holds.
            name: the User's username.
            ceiling: the personal key's permission ceiling.

        Returns:
            The User's principal id, password, and personal API key.

        Raises:
            WyrdError: Outside the context manager, for an invalid tenant id, or when a route refuses.

        """
        ...

    def seed_user_keys(self, user: str, count: int) -> list[str]:
        """Store ``count`` valid keys for User ``user`` with one creation time.

        Their listing pages across timestamp ties.

        Args:
            user: the User's principal id.
            count: how many keys to store.

        Returns:
            The stored keys' ids.

        Raises:
            WyrdError: Outside the context manager, for an invalid id, or
                when the write fails.

        """
        ...

    def bootstrap_service(self, roles: list[str], name: str = "svc") -> str:
        """Mint a fixture-tenant service principal and return its API key.

        Args:
            roles: Wyrd built-in role names (e.g. ``"bifrost_write"``). An
                empty list creates a principal with no grants, for negative
                RBAC journeys.
            name: the service principal's name.

        Returns:
            The new principal's API key.

        Raises:
            WyrdError: Outside the context manager, or when bootstrap fails or
                yields a user.

        """
        ...

    def credential_registered_service(self, card_ref: str, roles: list[str]) -> str:
        """Issue an API key for a registered Service Card's family runtime account.

        Registration creates no principal, so the account restricted to the
        Card's family is reused or created here. A client of the key that runs
        as the registered root may observe the component Cards its spec
        references.

        Args:
            card_ref: the canonical ``Kind/name@version`` identity of a
                Service already registered in the fixture tenant.
            roles: built-in role names granted to that account in addition
                to any it already holds.

        Returns:
            An API key for the family's runtime account.

        Raises:
            WyrdError: ``WYRD_TESTING_500_HARNESS_START`` for an unparsable
                ``card_ref``; ``WYRD_TESTING_500_HARNESS_BOOTSTRAP`` when the
                Card is not a Service or Agent or a write fails.

        """
        ...

    def remove_settled_execution_row(self, execution_id: str) -> None:
        """Remove a settled execution's scheduling row.

        Inspection then reads the execution from its retained records alone,
        as after cleanup of terminal coordination state.

        Args:
            execution_id: the settled execution's UUIDv7.

        Raises:
            WyrdError: ``WYRD_TESTING_500_HARNESS_START`` for an invalid ID, an
                execution with no settled row, or a failed delete.

        """
        ...

    def make_binding_due(self, binding_id: str) -> None:
        """Set a verification binding's next run time to database time.

        The scheduler then finds the binding due without moving a clock.

        Args:
            binding_id: the binding's UUIDv7.

        Raises:
            WyrdError: ``WYRD_TESTING_500_HARNESS_START`` for an invalid ID or
                a failed update.

        """
        ...

    def hold_publications(self, name: str) -> tuple[str, str]:
        """Admit one execution of a fresh Drift Verifier ``name`` and hold it running with four publications.

        Attempt 1 of step ``review`` publishes JSON ``verdict`` ``{"ok": true}``
        and JSON ``nothing`` ``null``; attempt 1 of step ``draft`` publishes
        file ``report`` (``# Report`` and a newline) and directory ``tree``
        (``a.md`` is ``alpha``, ``nested/b.md`` is ``beta``). Only for a server started
        without ``verification_runtime``, which would race for the execution.

        Args:
            name: the new Drift Verifier's Card name; its subject Service is
                ``{name}-subject``.

        Returns:
            The execution ID and the Verifier Card UID.

        Raises:
            WyrdError: ``WYRD_TESTING_500_HARNESS_START`` for an invalid
                ``name`` or a refused submission or publication.

        """
        ...

    def wait_for_baseline(self, verifier: str, timeout: float) -> None:
        """Return once Drift Verifier ``verifier``'s fitted baseline is ready.

        Args:
            verifier: the Verifier Card UID.
            timeout: the longest wait, in seconds.

        Raises:
            WyrdError: ``WYRD_VERIFICATION_409_BASELINE_NOT_READY`` when
                ``timeout`` elapses first; its ``details["baseline"]`` is the
                last observed baseline status, the same value
                ``card.status.verification`` serves. A harness error for an
                invalid UID or a negative or non-finite ``timeout``.
        """
        ...

    def scoped_api_key(self, role: str, permissions: list[str | dict[str, object]]) -> str:
        """Seed ``role`` with exactly ``permissions`` and return a service API key.

        Args:
            role: the role to seed; the service is also named ``role``.
            permissions: each a ``"resource:action"`` string granting every
                object of that operation, or a typed permission dict
                (``resource``, ``action``, ``scope``) naming objects such as one
                gateway model. A dict is stored as given, so one the current
                schema rejects reaches the server and is refused there.

        Raises:
            WyrdError: ``WYRD_TESTING_500_HARNESS_START`` for an unparsable
                permission string.

        Returns:
            An API key for the service holding exactly ``role``.

        """
        ...

    def revoke_scoped_role(self, role: str) -> None:
        """Revoke ``role`` from the service ``scoped_api_key`` minted for it.

        Access tokens exchanged afterwards resolve the revoked grant set.

        Args:
            role: a role ``scoped_api_key`` seeded.

        Raises:
            WyrdError: ``WYRD_TESTING_500_HARNESS_START`` when
                ``scoped_api_key`` never seeded ``role``.

        """
        ...

    def seed_tenant(self, slug: str) -> str:
        """Provision a second tenant for isolation journeys.

        The tenant is seeded with its built-in roles.

        Args:
            slug: the new tenant's slug.

        Returns:
            The new tenant's UUID string, for ``bootstrap_service_in_tenant()``.

        Raises:
            WyrdError: Outside the context manager, or when the tenant cannot
                be seeded.

        """
        ...

    def bootstrap_service_in_tenant(
        self, tenant_id: str, roles: list[str], name: str = "svc"
    ) -> str:
        """Mint a service principal under an explicit tenant; return its API key.

        Args:
            tenant_id: a tenant UUID string, such as one ``seed_tenant()``
                returned.
            roles: built-in role names, as for ``bootstrap_service()``.
            name: the service principal's name.

        Returns:
            The new principal's API key.

        Raises:
            WyrdError: ``WYRD_TESTING_500_HARNESS_START`` when ``tenant_id``
                does not parse.

        """
        ...

    def activate_human_sso(self, admin_key: str) -> None:
        """Activate the identity lane's Keycloak sign-in for ``admin_key``'s tenant.

        Maps ``wyrd-admins`` to ``admin`` and ``wyrd-viewers`` to ``reader``.
        Needs the identity lane's Keycloak.

        Args:
            admin_key: an API key of the tenant's administrator.

        Raises:
            WyrdError: The harness error outside the context manager; a
                ``PanicException`` when any served step fails.
        """
        ...

    def save_human_login(
        self, config_home: str | os.PathLike[str], tenant: str, username: str, password: str
    ) -> None:
        """Save ``username``'s login to ``tenant`` under ``config_home`` as ``wyrd auth login`` does.

        Args:
            config_home: the Wyrd configuration directory to save under.
            tenant: the tenant to log in to.
            username: the identity lane user.
            password: that user's password.

        Raises:
            WyrdError: The harness error outside the context manager; a
                ``PanicException`` when the login or the save fails.
        """
        ...

    def expire_saved_login(self, config_home: str | os.PathLike[str], tenant: str) -> None:
        """Make the saved login stale, so the next client renews it.

        Args:
            config_home: the Wyrd configuration directory holding the login.
            tenant: the saved login's tenant.

        Raises:
            WyrdError: The harness error outside the context manager; a
                ``PanicException`` when the login is missing or cannot be saved.
        """
        ...

    def saved_login_is_stale(self, config_home: str | os.PathLike[str], tenant: str) -> bool:
        """Return whether the saved login's access token has expired.

        Args:
            config_home: the Wyrd configuration directory holding the login.
            tenant: the saved login's tenant.

        Returns:
            ``True`` when the saved access token has expired.

        Raises:
            WyrdError: The harness error outside the context manager; a
                ``PanicException`` when the login is missing.
        """
        ...

    def revoke_saved_login(self, config_home: str | os.PathLike[str], tenant: str) -> None:
        """Revoke the saved login's refresh chain on the server, keeping the record.

        Args:
            config_home: the Wyrd configuration directory holding the login.
            tenant: the saved login's tenant.

        Raises:
            WyrdError: The harness error outside the context manager; a
                ``PanicException`` when the login is not ready or the server
                refuses the revocation.
        """
        ...

class HeldMemory:
    """Process memory a journey holds on its test server.

    A context manager over an already held charge: leaving the ``with`` block
    or calling ``release`` returns the memory.
    """

    def __enter__(self) -> HeldMemory: ...
    def __exit__(self, exc_type: object, exc_value: object, traceback: object) -> bool: ...
    def release(self) -> None:
        """Return the memory; releasing twice does nothing."""
        ...

class UnmigratedDatabase:
    """One isolated, empty Postgres database (testing feature only).

    Entering creates the database inside the repository-managed test Postgres;
    exiting drops it. Hand ``url`` to a deployment process under test as its
    ``WYRD_DATABASE_URL``; that process applies migrations itself.
    """

    def __init__(self) -> None:
        """Create an unentered handle; entering the ``with`` block creates the database."""
        ...

    def __enter__(self) -> UnmigratedDatabase: ...
    def __exit__(self, exc_type: object, exc_value: object, traceback: object) -> bool: ...
    @property
    def url(self) -> str:
        """Platform-login URL of the entered database.

        Raises:
            WyrdError: The harness error outside the context manager.
        """
        ...

class GithubAppMock:
    """A loopback GitHub serving the test App (testing feature only).

    Pass it to ``WyrdTestServer(github=...)`` and script installations, users,
    and the signed-in GitHub user before a browser completes a connection.
    """

    def __init__(self) -> None:
        """Start the mock on a loopback port.

        Raises:
            WyrdError: The harness error when no port can be bound.
        """
        ...

    @property
    def host(self) -> str:
        """The ``host:port`` Wyrd reports in its connection view."""
        ...

    def add_installation(self, id: int, repositories: list[tuple[int, str]]) -> None:
        """Install the test App as ``id``, replacing any installation ``id``.

        Args:
            id: the installation id.
            repositories: the selected repositories as ``(id, "owner/name")``.
        """
        ...

    def add_user(self, login: str, installations: list[int]) -> None:
        """Create GitHub user ``login``.

        Args:
            login: the user's login.
            installations: the installation ids the user can access.
        """
        ...

    def hide_repository(self, login: str, repository_id: int) -> None:
        """Deny a user one repository.

        Args:
            login: the user's login.
            repository_id: the repository the user cannot reach.
        """
        ...

    def sign_in(self, login: str) -> None:
        """Sign the browser in to GitHub.

        Args:
            login: the GitHub user every browser is signed in as.
        """
        ...

    def install_target(self, id: int) -> None:
        """Make the install page select one installation.

        Args:
            id: the installation id the install page selects.
        """
        ...

    def secrets(self) -> list[str]:
        """Every code and token the mock issued plus the App's secrets.

        Returns:
            Values none of which may appear in anything Wyrd returns.
        """
        ...

    def set_pull_request(
        self,
        repository: int,
        number: int,
        base_sha: str,
        head_sha: str,
        *,
        draft: bool = False,
        open: bool = True,
    ) -> None:
        """Set a pull request's current state, replacing any earlier one.

        Args:
            repository: the base repository id.
            number: the pull request number.
            base_sha: the ``main`` base commit.
            head_sha: the head commit, from the same repository.
            draft: whether the pull request is a draft.
            open: whether the pull request is open.
        """
        ...

    def pull_request_event(
        self, installation: int, repository: int, number: int, action: str
    ) -> dict[str, Any]:
        """GitHub's ``pull_request`` webhook payload from the pull request's current state.

        Args:
            installation: the installation id.
            repository: the base repository id.
            number: the pull request number.
            action: the webhook action, such as ``"opened"`` or ``"synchronize"``.
        """
        ...

    def deliver(self, server_base: str, event: str, payload: Any) -> int:
        """Deliver one webhook signed with the configured secret.

        Args:
            server_base: the Wyrd server's base URL.
            event: the ``X-GitHub-Event`` name.
            payload: the JSON-compatible event body.

        Returns:
            The HTTP status Wyrd answered.

        Raises:
            WyrdError: The harness error when the request cannot be sent.
        """
        ...

class GithubBrowser:
    """A browser signed in to one Wyrd tenant (testing feature only).

    Follows redirects across Wyrd and the ``GithubAppMock``, keeping Wyrd's
    cookies, as a person completing a GitHub connection does.
    """

    @staticmethod
    def sign_in_password(
        server_base: str, tenant: str, username: str, password: str
    ) -> GithubBrowser:
        """Sign a browser in as a local human password User through ``/auth/browser/password/login``.

        Args:
            server_base: the Wyrd server's base URL.
            tenant: the tenant slug to sign in to.
            username: the User's username.
            password: the User's password.

        Raises:
            WyrdError: The harness error when sign-in refuses or cannot be sent.
        """
        ...

    def open(self, url: str) -> tuple[int, Any, list[str]]:
        """Navigate to ``url`` and follow redirects to a final answer.

        Args:
            url: the URL to open.

        Returns:
            The final status, the final body (parsed JSON, else text), and
            every URL visited in order.

        Raises:
            WyrdError: The harness error when a hop cannot be sent or the
                chain is longer than ten redirects.
        """
        ...

__all__ = [
    "MIN_SCRIBE_OUTBOX_CAPACITY",
    "GithubAppMock",
    "GithubBrowser",
    "HeldMemory",
    "UnmigratedDatabase",
    "WyrdTestServer",
]
