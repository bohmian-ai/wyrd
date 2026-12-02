//! Thin napi projection of the Rust-owned tenant principal handle.
//!
//! Every operation delegates to `wyrd_client::principals::Principals`; this
//! module only parses Node strings into wire types and projects the server's
//! responses through [`NativeLifecycleResult`].

use std::result::Result as StdResult;

use napi::Env;
use napi::bindgen_prelude::PromiseRaw;
use napi_derive::napi;
use wyrd_client::principals::{
    AccessGroupId, AccessQuery, CreateGroupRequest, CreateRoleBindingRequest,
    CreateServicePrincipalRequest, CredentialListQuery, PrincipalId, PrincipalQuery, Principals,
    PutRoleRequest, RevokePrincipalRequest, RoleBindingId, RoleBindingQuery, RoleQuery,
    WorkloadRestriction,
};
use wyrd_spec::error::WyrdError;

use crate::client::NativeWyrdClient;
use crate::operators::decode;
use crate::{NativeLifecycleResult, NativeWyrdError};

/// Decode one principal id string.
///
/// # Errors
/// Returns `WYRD_SPEC_400_VALIDATION` naming `principal_id` for a non-UUID.
fn principal_id(id: String) -> StdResult<PrincipalId, WyrdError> {
    decode("principal_id", &serde_json::Value::String(id).to_string())
}

/// Tenant principal handle over the shared `wyrd_client` handle.
#[napi]
pub struct NativePrincipals {
    /// Shared handle owning transport and authentication.
    principals: Principals,
}

/// Closed result of connecting one principal handle: the handle or a
/// catalog error.
#[napi(object, object_from_js = false)]
pub struct NativePrincipalsConnection {
    /// Connected handle when the connection succeeded.
    pub handle: Option<NativePrincipals>,
    /// Catalog failure otherwise.
    pub error: Option<NativeWyrdError>,
}

#[napi]
impl NativeWyrdClient {
    /// Connects one principal handle that calls the server as this client.
    ///
    /// Completes any credential exchange this client requires before
    /// resolving, as `Principals::connect_with` does; the public TypeScript
    /// `Principals.connect` passes the caller's client or the ambient one. A refused
    /// or unreachable exchange is returned as catalog metadata.
    ///
    /// # Errors
    ///
    /// Never returns a napi error; failures are carried in the result.
    #[napi]
    pub fn principals<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativePrincipalsConnection>> {
        let client = self.client.clone();
        crate::trace::spawn(env, async move {
            Ok(match Principals::connect_with(&client).await {
                Ok(principals) => NativePrincipalsConnection {
                    handle: Some(NativePrincipals { principals }),
                    error: None,
                },
                Err(error) => NativePrincipalsConnection {
                    handle: None,
                    error: Some(NativeWyrdError::from_wyrd(&error)),
                },
            })
        })
    }
}

#[napi]
impl NativePrincipals {
    /// Creates an unbound Service principal from a serialized
    /// `CreateServicePrincipalRequest`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed request or server refusal is returned in the result.
    #[napi]
    pub fn create_service_principal<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = match decode::<CreateServicePrincipalRequest>("request", &request_json) {
                Ok(request) => principals.create_service_principal(&request).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Issues one more credential for a Service or Agent principal.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the credential cannot be serialized; a
    /// malformed id or server refusal is returned in the result.
    #[napi]
    pub fn issue_credential<'env>(
        &self,
        env: &'env Env,
        principal_id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = match self::principal_id(principal_id) {
                Ok(id) => principals.issue_credential(&id).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Lists a principal's credential metadata.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the list cannot be serialized; a
    /// malformed id or server refusal is returned in the result.
    #[napi]
    pub fn list_credentials<'env>(
        &self,
        env: &'env Env,
        principal_id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = match self::principal_id(principal_id) {
                Ok(id) => principals.list_credentials(&id).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Reads one page of a principal's credential metadata from a serialized
    /// `CredentialListQuery`; an omitted limit reads 50.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the page cannot be serialized; a
    /// malformed id or query, or a server refusal, is returned in the result.
    #[napi]
    pub fn list_credentials_page<'env>(
        &self,
        env: &'env Env,
        principal_id: String,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = match (
                self::principal_id(principal_id),
                decode::<CredentialListQuery>("query", &query_json),
            ) {
                (Ok(id), Ok(query)) => principals.list_credentials_page(&id, query).await,
                (Err(error), _) | (_, Err(error)) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Reads the calling User's safe profile.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the profile cannot be serialized; a
    /// server refusal is returned in the result.
    #[napi]
    pub fn me<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(principals.me().await)
        })
    }

    /// Revokes one credential of a principal.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the outcome cannot be serialized; a
    /// malformed id or server refusal is returned in the result.
    #[napi]
    pub fn revoke_credential<'env>(
        &self,
        env: &'env Env,
        principal_id: String,
        credential_id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let credential = decode(
                "credential_id",
                &serde_json::Value::String(credential_id).to_string(),
            );
            let result = match (self::principal_id(principal_id), credential) {
                (Ok(id), Ok(credential)) => principals.revoke_credential(&id, credential).await,
                (Err(error), _) | (_, Err(error)) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Revokes a principal and every credential it holds.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the outcome cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn revoke_principal<'env>(
        &self,
        env: &'env Env,
        principal_id: String,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = match (
                self::principal_id(principal_id),
                decode::<RevokePrincipalRequest>("request", &request_json),
            ) {
                (Ok(id), Ok(request)) => principals.revoke_principal(&id, &request).await,
                (Err(error), _) | (_, Err(error)) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Replaces a Service principal's workload restriction from a serialized
    /// `WorkloadRestriction`, resolving the updated `PrincipalSummary`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the summary cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn set_workload_restriction<'env>(
        &self,
        env: &'env Env,
        principal_id: String,
        restriction_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = match (
                self::principal_id(principal_id),
                decode::<WorkloadRestriction>("restriction", &restriction_json),
            ) {
                (Ok(id), Ok(restriction)) => {
                    principals.set_workload_restriction(&id, &restriction).await
                }
                (Err(error), _) | (_, Err(error)) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Lists one page of assignable principals from a serialized
    /// `PrincipalQuery`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the page cannot be serialized; a
    /// malformed query or server refusal is returned in the result.
    #[napi]
    pub fn list<'env>(
        &self,
        env: &'env Env,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = match decode::<PrincipalQuery>("query", &query_json) {
                Ok(query) => principals.list(&query).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Reads one account's current access: the page of bindings a
    /// serialized `AccessQuery` names, their sources, and the permissions
    /// every binding compiles to.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn access<'env>(
        &self,
        env: &'env Env,
        principal_id: String,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = async {
                let principal = self::principal_id(principal_id)?;
                let query = decode::<AccessQuery>("query", &query_json)?;
                principals.access(&principal, &query).await
            }
            .await;
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Lists the page of roles and their operations a serialized
    /// `RoleQuery` names.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn roles<'env>(
        &self,
        env: &'env Env,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = async {
                let query = decode::<RoleQuery>("query", &query_json)?;
                principals.roles(&query).await
            }
            .await;
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Creates or replaces a custom role from a serialized `PutRoleRequest`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn put_role<'env>(
        &self,
        env: &'env Env,
        role: String,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = async {
                let request = decode::<PutRoleRequest>("request", &request_json)?;
                principals.put_role(&role, &request).await
            }
            .await;
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Deletes an unbound custom role.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn delete_role<'env>(
        &self,
        env: &'env Env,
        role: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(principals.delete_role(&role).await)
        })
    }

    /// Lists bindings matching a serialized `RoleBindingQuery`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn bindings<'env>(
        &self,
        env: &'env Env,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = async {
                let request = decode::<RoleBindingQuery>("query", &query_json)?;
                principals.bindings(&request).await
            }
            .await;
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Binds a role at a scope from a serialized `CreateRoleBindingRequest`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn bind<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = async {
                let request = decode::<CreateRoleBindingRequest>("request", &request_json)?;
                principals.bind(&request).await
            }
            .await;
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Removes one directly administered binding.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn unbind<'env>(
        &self,
        env: &'env Env,
        binding_id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = async {
                let id = decode::<RoleBindingId>(
                    "binding_id",
                    &serde_json::Value::String(binding_id).to_string(),
                )?;
                principals.unbind(&id).await
            }
            .await;
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Lists local groups and their members.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn groups<'env>(
        &self,
        env: &'env Env,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(principals.groups().await)
        })
    }

    /// Creates a local group from a serialized `CreateGroupRequest`.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn create_group<'env>(
        &self,
        env: &'env Env,
        request_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = async {
                let request = decode::<CreateGroupRequest>("request", &request_json)?;
                principals.create_group(&request).await
            }
            .await;
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Deletes a local group with its memberships and bindings.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn delete_group<'env>(
        &self,
        env: &'env Env,
        group_id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = async {
                let id = decode::<AccessGroupId>(
                    "group_id",
                    &serde_json::Value::String(group_id).to_string(),
                )?;
                principals.delete_group(&id).await
            }
            .await;
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Adds an account to a local group.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn add_group_member<'env>(
        &self,
        env: &'env Env,
        group_id: String,
        principal_id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = async {
                let id = decode::<AccessGroupId>(
                    "group_id",
                    &serde_json::Value::String(group_id).to_string(),
                )?;
                let principal = self::principal_id(principal_id)?;
                principals.add_group_member(&id, &principal).await
            }
            .await;
            NativeLifecycleResult::outcome(result)
        })
    }

    /// Removes an account from a local group.
    ///
    /// # Errors
    ///
    /// Returns a napi error only when the response cannot be serialized; a
    /// malformed argument or server refusal is returned in the result.
    #[napi]
    pub fn remove_group_member<'env>(
        &self,
        env: &'env Env,
        group_id: String,
        principal_id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let principals = self.principals.clone();
        crate::trace::spawn(env, async move {
            let result = async {
                let id = decode::<AccessGroupId>(
                    "group_id",
                    &serde_json::Value::String(group_id).to_string(),
                )?;
                let principal = self::principal_id(principal_id)?;
                principals.remove_group_member(&id, &principal).await
            }
            .await;
            NativeLifecycleResult::outcome(result)
        })
    }
}
