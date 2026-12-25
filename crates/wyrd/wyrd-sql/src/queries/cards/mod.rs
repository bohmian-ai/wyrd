//! Tenant-scoped CRUD for `wyrd.cards`.
#![deny(missing_docs)]

use wyrd_spec::error::WyrdError;

/// Redact database diagnostics at the public registry boundary.
pub(super) fn registry_db_error(error: impl std::fmt::Display) -> WyrdError {
    tracing::error!(%error, "card registry database operation failed");
    WyrdError::registry_unavailable("card registry unavailable")
}

mod declare;
mod delete;
mod field_resolver;
mod get;
mod lifecycle;
mod list;
mod lookup;

pub mod relationships;
mod repository;
mod version_query;
mod version_resolve;
mod version_sql;

pub use declare::{
    CardArtifactManifestRow, CardDeclarationOperationRow, DeclaredCardRow, NewCardRow,
    NewDeclarationOperation, commit_declaration_operation, declaration_request_hash,
    insert_artifact_manifest_rows, insert_card_row, insert_declaration_operation,
    lookup_existing_operation, lookup_expired_operation, manifest_rows_for_init,
    mark_manifest_upload_initialized, select_card_uids_by_ref_batch,
};
pub use delete::{
    CardDeleteState, soft_delete_card, soft_delete_card_by_ref, soft_delete_card_with_kind,
    soft_delete_card_with_state,
};
pub use get::{
    card_scopes, fetch_card_row, find_card_by_ref, get_card_by_ref, get_card_by_uid,
    get_card_for_reconciliation, get_cards_by_uids,
};
pub use lifecycle::{
    CardManifestCompletionRow, CardReconcileClaim, MAX_RECONCILE_ATTEMPTS, RECONCILE_KIND_BLOB,
    RECONCILE_KIND_CLEANUP, RECONCILE_KIND_DECLARATION, RECONCILE_KIND_FINALIZATION, activate_card,
    claim_card_reconciliation, fail_card, lock_card_reconciliation_lease,
    lock_pending_card_for_activation, manifest_completion_rows, mark_card_reconciliation_succeeded,
    mark_manifest_verified, record_blob_failure, record_card_blob,
    record_card_reconciliation_failure, reschedule_card_reconciliation,
    schedule_card_reconciliation,
};
pub(crate) use list::push_visible_as;
pub use list::{
    CardInventory, CardQuery, ListCursor, ListOrder, ListPage, ListPosition, MAX_LIST_LIMIT,
    card_inventory, check_uid_exists, find_card_by_spec_hash, query_cards,
};
pub use lookup::{
    CardLookupRow, InboundSource, ObjectOwners, RelatedQuery, RepositoryListPage,
    RepositoryListQuery, RepositoryListRow, list_repositories, lookup_cards, object_owners,
    related_cards,
};
pub use relationships::{persist_outbound_relationships, recheck_active_card_refs};
pub use repository::{
    RepositorySelection, SelectedRepository, hold_pending_member, lock_card_repository_selections,
    record_repository_selection, repository_family_identity, repository_family_name,
    repository_status, selected_repository, settle_repository_selection,
};
pub use version_query::{get_latest_card_by_range, list_versions};
pub use version_resolve::{Resolution, SubmittedCardIdentity, resolve_version};
pub use version_sql::lock_version_line;
