//! Scoped grants of published execution records, bound as a tenant
//! administrator binds them.

use uuid::Uuid;
use vala_sql::queries::olap_catalog::ExecutionGrant;
use wyrd_client::{Principals, WyrdClient};
use wyrd_runtime::Permission;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{
    BifrostPermissionScope, BifrostTableScope, BindingSubject, CardPermissionScope,
    CreateRoleBindingRequest, Operation, PermissionScope, PutRoleRequest, RoleBindingView,
};
use wyrd_spec::error::WyrdError;

/// The `bifrost.verification` table identity `table_uid`, as a grant names it.
fn table_scope(table_uid: Uuid) -> PermissionScope {
    PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
        catalog: "bifrost".to_owned(),
        schema: "verification".to_owned(),
        table_uid,
    }))
}

/// The permission to query the records `grant` names of `tenant`, for a role
/// seeded without the access API.
#[must_use]
pub fn execution_read(tenant: DataTenantId, grant: ExecutionGrant) -> Permission {
    Permission::bifrost_query_read().at(table_scope(grant.table_uid(tenant)))
}

/// Lets readers query chosen [`ExecutionGrant`]s of chosen parents, over the
/// public access API alone.
///
/// Every step is one an administrator takes: read the tenant's ID from their
/// own profile, define a role holding only `bifrost_query:read`, and bind it
/// at the identity of each right beside the parents the reader may see.
/// Neither half shows anything without the other.
pub struct ExecutionGrants {
    /// The administrator's access API.
    principals: Principals,
    /// The administrator's tenant, which every right's identity is derived
    /// from.
    tenant: DataTenantId,
}

impl ExecutionGrants {
    /// The custom role bound at each right.
    const ROLE: &'static str = "execution_records";

    /// Act as the User administrator `admin` is signed in as, and define the
    /// role this binds.
    ///
    /// # Errors
    /// Returns the server's refusal when the caller is not a User or may not
    /// administer the tenant.
    pub async fn connect_with(admin: &WyrdClient) -> Result<Self, WyrdError> {
        let principals = Principals::connect_with(admin).await?;
        let tenant = principals.me().await?.tenant_id;
        let request = PutRoleRequest {
            operations: vec![Operation::of(&Permission::bifrost_query_read())],
            description: None,
        };
        principals.put_role(Self::ROLE, &request).await?;
        Ok(Self { principals, tenant })
    }

    /// The access API the grants are made through, for unbinding one.
    #[must_use]
    pub const fn principals(&self) -> &Principals {
        &self.principals
    }

    /// Let `subject` see the executions of `parents` and, of their published
    /// records, exactly what `grants` name. Returns the bindings made: one per
    /// parent, then one per grant, each in the order given.
    ///
    /// # Errors
    /// Returns the server's refusal of the first binding it does not make;
    /// those before it stand.
    pub async fn bind(
        &self,
        subject: &BindingSubject,
        parents: &[CardPermissionScope],
        grants: &[ExecutionGrant],
    ) -> Result<Vec<RoleBindingView>, WyrdError> {
        let mut bindings = Vec::with_capacity(parents.len() + grants.len());
        for parent in parents {
            let request = CreateRoleBindingRequest {
                subject: subject.clone(),
                role: "viewer".to_owned(),
                scope: PermissionScope::Card(parent.clone()),
            };
            bindings.push(self.principals.bind(&request).await?);
        }
        for grant in grants {
            let table_uid = grant.table_uid(self.tenant);
            bindings.push(self.bind_table(subject, table_uid).await?);
        }
        Ok(bindings)
    }

    /// Bind `subject` to query the `bifrost.verification` table identity
    /// `table_uid`, whatever that identity is.
    ///
    /// # Errors
    /// Returns the server's refusal, such as of an identity this tenant does
    /// not have.
    pub async fn bind_table(
        &self,
        subject: &BindingSubject,
        table_uid: Uuid,
    ) -> Result<RoleBindingView, WyrdError> {
        let request = CreateRoleBindingRequest {
            subject: subject.clone(),
            role: Self::ROLE.to_owned(),
            scope: table_scope(table_uid),
        };
        self.principals.bind(&request).await
    }
}
