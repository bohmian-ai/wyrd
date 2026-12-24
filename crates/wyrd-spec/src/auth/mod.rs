//! Authentication request and response contracts.

mod access;
mod admin;
mod attribution;
mod browser;
mod device;
mod human_connection;
mod oidc;
mod permission;
mod permission_scope;
mod platform_identity;
mod principal_id;
mod principal_kind;
mod revoke;
mod secret_bearer;
mod social;
mod tenant_admin;
mod tenant_principals;
mod token;
mod workload;

pub use access::{
    ACCESS_GRANT_PAGE_SIZE, AccessCounts, AccessGrant, AccessQuery, AccessSummary, BindingSubject,
    CreateGroupRequest, CreateRoleBindingRequest, DeleteGroupArgs, DeleteRoleArgs, GrantSource,
    GroupList, GroupMember, GroupMemberArgs, GroupView, ListAccessArgs, NoApplicableOperation,
    Operation, PermissionCatalog, PermissionCatalogEntry, PermissionScopeKind, PrincipalAccessArgs,
    PutRoleArgs, PutRoleRequest, ROLE_PAGE_SIZE, RoleBindingList, RoleBindingQuery,
    RoleBindingView, RoleList, RoleQuery, RoleView, ScopedRoleAssignment, UnbindArgs,
    compatible_scopes, compile_binding, is_custom_role_operation, permission_catalog,
    validate_operation_scope,
};
pub use admin::{
    ClaimMappingPayload, ClientAuthKind, CreateTrustedIssuerRequest, CreateWorkloadBindingRequest,
    IssuerTokenPolicy, ReplaceTrustedIssuerSecretRequest, TrustedIssuerPage, TrustedIssuerQuery,
    TrustedIssuerView, WorkloadBindingView,
};
pub use attribution::Attribution;
pub use browser::{
    BrowserCredential, BrowserLoginRequest, BrowserLoginResponse, BrowserLogoutRequest,
    BrowserSessionQuery, BrowserSessionView, BrowserSessionsResponse, ContactRequest,
    ContactVerifyRequest, DiscoveredWorkspace, DiscoveryPage, DiscoveryQuery, DiscoveryRequest,
    DiscoveryVerifyRequest, LocalCredentials, PasswordChangeRequest, PasswordLoginRequest,
    PasswordResetCodeRequest, PasswordResetRequest, PasswordSignupRequest, ProofStatus,
    ProofStatusResponse, SignupBeginRequest, SignupCompleteRequest, SignupCompleteResponse,
    SignupProofMethod, SignupProofResponse, SignupVerifyRequest, is_bare_http_origin,
};
pub use device::{DeviceAuthorization, DeviceAuthorizationRequest, TokenRevocationRequest};
pub use human_connection::{
    ConnectionActivate, ConnectionInput, ConnectionTestRequest, ConnectionTestResponse,
    HUMAN_SUBJECT_CLAIM, HumanClientAuth, HumanConnectionState, HumanConnectionView,
    HumanConnectionsResponse, LoginPolicyChange, LoginPolicyConnection, LoginPolicyView,
    refuse_human_trusted_issuer,
};
pub use oidc::{
    AbsoluteUrl, CallbackQuery, ConnectionTester, IssuerUrl, LoginInitResponse, LoginInitiation,
    ProviderResponse, Sha256Hex, Sha256HexError, UrlParseError,
};
pub use permission::{
    Action, Permission, PermissionParseError, PermissionSet, Resource, UnrepresentableIntersection,
};
pub use permission_scope::{
    BifrostPermissionScope, BifrostSchemaScope, BifrostTableScope, CardPermissionScope,
    GatewayAccess, PermissionScope, PermissionScopeError,
};
pub use platform_identity::{
    ConfigurePlatformOidcRequest, IssuePlatformCredentialRequest, PlatformBrowserMethod,
    PlatformBrowserSessionView, PlatformCallbackRequest, PlatformClientAuth, PlatformLoginRequest,
    PlatformOidcConnectionView, PlatformPasswordLoginRequest, PlatformPasswordReauthRequest,
    PlatformPrincipalListResponse, PlatformPrincipalQuery, PlatformPrincipalStatusFilter,
    PlatformPrincipalSummary, PlatformSignInMethods, RegisterPlatformAdminRequest,
    RegisterPlatformAdminResponse, SetPlatformPasswordRequest, SetPlatformPrincipalStatusRequest,
};
pub use principal_id::{PLATFORM_AUDIT_PRINCIPAL, PrincipalId};
pub use principal_kind::PrincipalKindTag;
pub use revoke::{REASON_MAX_BYTES, RevokePrincipalRequest};
pub use secret_bearer::SecretBearer;
pub use social::{
    ConfigureMailRelayRequest, ConfigureSocialProviderRequest, CreationMethods, EmailMethods,
    EnableSocialProviderRequest, LoginMethodsQuery, LoginMethodsResponse, LoginSettings,
    MailRelayView, MailSettings, MailTestRequest, MailTestResponse, SignInMethods, SignupChallenge,
    SmtpTls, SocialProvider, SocialProviderState, SocialProviderTestRequest,
    SocialProviderTestResponse, SocialProviderView, SocialProvidersResponse,
};
pub use tenant_admin::{
    CreateTenantRequest, CreateTenantResponse, OwnerInvitationView, PlatformOverview,
    ProvisionedHumanAdmin, ProvisionedTenant, ProvisionedTenantAdmin, RecoverTenantAdminRequest,
    ReplaceOwnerInvitationRequest, ReserveTenantRequest, ReservedTenant, SetTenantStatusRequest,
    TenantHumanAdmin, TenantListQuery, TenantListResponse, TenantStatusFilter,
};
pub use tenant_principals::{
    AccountAuthentication, CREDENTIAL_CURSOR_MAX_BYTES, CREDENTIAL_PAGE_DEFAULT,
    CREDENTIAL_PAGE_MAX, CreateServicePrincipalRequest, CreateServicePrincipalResponse,
    CreateUserCredentialRequest, CreateUserInvitationRequest, CreateUserRequest, CreatedUser,
    CredentialListQuery, CredentialListResponse, CredentialMetadata, CredentialRevoked,
    CurrentUserArgs, CurrentUserProfile, INVITATION_RECIPIENTS_MAX, InvitationDelivery,
    IssuedCredential, IssuedUserInvitation, IssuedUserInvitations, IssuedUserPasswordReset,
    ListCredentialsArgs, PrincipalChoice, PrincipalChoicePage, PrincipalChoiceQuery, PrincipalPage,
    PrincipalQuery, PrincipalStatus, PrincipalStatusCounts, PrincipalSummary, RevokeCredentialArgs,
    RoleSource, SetWorkloadRestrictionArgs, USER_CREDENTIAL_MAX_LIFETIME_SECONDS,
    USER_CREDENTIAL_NAME_MAX_CHARS, UserInvitationList, UserInvitationView, UserPasswordResetView,
};
pub use token::{
    AuthorizationServerMetadata, ExchangeTokenType, OAuthClientId, OAuthErrorCode,
    OAuthErrorResponse, TENANT_ROUTE_HEADER, TenantRoute, TokenAudience, TokenRequest,
    TokenResponse, TokenType,
};
pub use workload::{
    CardAccess, DEPLOYMENT_ENVIRONMENT_HEADER, FamilyRestriction, MAX_SCOPED_CARDS,
    WORKLOAD_UID_HEADER, WorkloadFamily, WorkloadKind, WorkloadRestriction,
    deployment_environment_selector, workload_uid_selector,
};
