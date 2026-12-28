//! The table identity and physical schema a peer's scan assignment is resolved
//! by.

use std::sync::Arc;
use std::time::Instant;

use arrow::datatypes::SchemaRef;
use tokio::sync::OnceCell;
use vala_sql::queries::oracle_reader_authority::{CutTableRef, TableCut};
use wyrd_spec::DataTenantId;

use super::{BifrostCatalog, RegistrationSlot, TableDefinition, TableUid};
use crate::catalog::error::BifrostCatalogError;
use crate::catalog::{TableRef, TenantTableBinding};
use crate::schema::SchemaFingerprint;

/// Where a [`RegisteredTable`] found its schema when it was resolved.
#[derive(Debug)]
enum SchemaReference {
    /// The definition this node already held.
    Definition(Arc<TableDefinition>),
    /// Location of the immutable metadata document of a cut already read.
    Metadata(String),
    /// Nothing usable; the first schema use reads a cut.
    Unread,
}

/// The one outcome of a schema load, shared by everything that asks for it.
type SchemaOutcome = Result<SchemaRef, Arc<BifrostCatalogError>>;

/// One table whose registered UID matched the one a query pinned.
///
/// Resolved once per query and table by [`BifrostCatalog::registered_table`]
/// and shared by everything the query reads of that table on this node, so
/// the identity is never looked up again and the schema is loaded only when
/// something needs it, once. It holds no hot file of any cut it was read from.
pub struct RegisteredTable {
    /// Catalog the schema is read through; `None` only for a fixture whose
    /// schema is already resolved.
    catalog: Option<Arc<BifrostCatalog>>,
    /// Tenant-qualified table.
    binding: TenantTableBinding,
    /// Registered UID, equal to the pinned one.
    table_uid: TableUid,
    /// Oldest cut read whose pointer outlives the query.
    not_before: Option<Instant>,
    /// Schema source known when the identity was resolved.
    reference: SchemaReference,
    /// Schema of `reference`, resolved on first use.
    schema: OnceCell<SchemaOutcome>,
    /// Schema of the one forced fresh read a fingerprint mismatch allows.
    refreshed: OnceCell<SchemaOutcome>,
}

impl std::fmt::Debug for RegisteredTable {
    /// Renders the table and its UID; the catalog holds connections.
    ///
    /// # Errors
    /// Returns the formatter's error unchanged.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RegisteredTable")
            .field("table", &self.binding.table_ref)
            .field("table_uid", &self.table_uid)
            .finish_non_exhaustive()
    }
}

impl RegisteredTable {
    /// Builds a table of `schema` that no catalog registered, for fixtures
    /// below the catalog.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn for_test(binding: TenantTableBinding, schema: SchemaRef) -> Self {
        Self {
            catalog: None,
            binding,
            table_uid: TableUid::from_bytes([0; 16]),
            not_before: None,
            reference: SchemaReference::Unread,
            schema: OnceCell::new_with(Some(Ok(schema))),
            refreshed: OnceCell::new(),
        }
    }

    /// Returns the tenant-qualified table this is.
    #[must_use]
    pub const fn binding(&self) -> &TenantTableBinding {
        &self.binding
    }

    /// Returns the physical Arrow schema whose fingerprint is `expected`, the
    /// provider's schema including managed columns.
    ///
    /// The first use loads the schema of what this node held when the
    /// identity was resolved: at most one cut statement, and none when a
    /// definition or metadata location was already known. A different
    /// fingerprint then allows one fresh cut read past every cache, since the
    /// query may have pinned an edit this node had not heard of; when that
    /// matches, the caches it disproves are evicted. Concurrent callers share
    /// each load. Its outcome stands for the life of this table, a failure
    /// included, so nothing is read again after it; only a load whose caller
    /// was cancelled before it ended is begun anew.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::TableNotFound`] when the table is now
    /// registered under another UID, before its document is opened,
    /// [`BifrostCatalogError::FingerprintMismatch`] when the fresh schema also
    /// differs from `expected`, and a catalog error when the cut or its
    /// document cannot be read.
    pub async fn schema(&self, expected: &str) -> SchemaOutcome {
        let matches = |schema: &SchemaRef| {
            hex::encode(SchemaFingerprint::from_arrow_schema(schema).as_ref()) == expected
        };
        let schema = self
            .schema
            .get_or_init(|| async { self.first_schema().await.map_err(Arc::new) })
            .await
            .clone()?;
        if matches(&schema) {
            return Ok(schema);
        }
        let refreshed = self
            .refreshed
            .get_or_init(|| async {
                let schema = self.fresh_schema().await.map_err(Arc::new)?;
                if matches(&schema)
                    && let Some(catalog) = &self.catalog
                {
                    let (tenant, table) = (self.binding.tenant, &self.binding.table_ref);
                    // The cut first, so that no resolution refills an identity
                    // from the cut being dropped.
                    catalog.evict_cut(tenant, table);
                    catalog.evict_current_definition(table, tenant);
                }
                Ok(schema)
            })
            .await
            .clone()?;
        if matches(&refreshed) {
            return Ok(refreshed);
        }
        Err(Arc::new(self.fingerprint_mismatch()))
    }

    /// Loads the schema of a cut read past every cache.
    ///
    /// # Errors
    /// Returns the errors of [`Self::schema`] other than a mismatch.
    async fn fresh_schema(&self) -> Result<SchemaRef, BifrostCatalogError> {
        let catalog = self.catalog()?;
        let tables = std::slice::from_ref(&self.binding.table_ref);
        let cuts = catalog.read_cut(self.binding.tenant, tables).await?;
        self.cut_schema(catalog, cuts.first()).await
    }

    /// Loads the schema of [`Self::reference`].
    ///
    /// # Errors
    /// Returns the errors of [`Self::schema`] other than a mismatch.
    async fn first_schema(&self) -> Result<SchemaRef, BifrostCatalogError> {
        let catalog = self.catalog()?;
        match &self.reference {
            SchemaReference::Definition(definition) => arrow_schema(definition),
            SchemaReference::Metadata(location) => self.document_schema(catalog, location).await,
            SchemaReference::Unread => {
                let cuts = catalog
                    .read_cut_cached_for_bindings(
                        self.binding.tenant,
                        std::slice::from_ref(&self.binding.table_ref),
                        std::slice::from_ref(&self.binding),
                        self.not_before,
                    )
                    .await?;
                self.cut_schema(catalog, cuts.first().map(Arc::as_ref))
                    .await
            }
        }
    }

    /// Loads the schema of a cut read after the identity was resolved,
    /// checking its UID before opening its document.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::TableNotFound`] when `cut` is missing or
    /// names another UID, and a catalog error when its document cannot be read.
    async fn cut_schema(
        &self,
        catalog: &BifrostCatalog,
        cut: Option<&TableCut>,
    ) -> Result<SchemaRef, BifrostCatalogError> {
        let cut = cut
            .filter(|cut| cut.identity.table_uid == *self.table_uid.as_bytes())
            .ok_or_else(|| BifrostCatalogError::TableNotFound(self.binding.table_ref.fqn()))?;
        self.document_schema(catalog, &cut.metadata_location).await
    }

    /// Loads the schema of the immutable metadata document at `location`.
    ///
    /// # Errors
    /// Returns a catalog error when the document cannot be read or rebuilds no
    /// valid definition.
    async fn document_schema(
        &self,
        catalog: &BifrostCatalog,
        location: &str,
    ) -> Result<SchemaRef, BifrostCatalogError> {
        let metadata = catalog.cut_metadata(location).await?;
        arrow_schema(&TableDefinition::of_metadata(
            &self.binding.table_ref.fqn(),
            &metadata,
        )?)
    }

    /// Returns the catalog an unresolved schema is read through.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::FingerprintMismatch`] for a fixture,
    /// which has only its own schema.
    fn catalog(&self) -> Result<&Arc<BifrostCatalog>, BifrostCatalogError> {
        self.catalog
            .as_ref()
            .ok_or_else(|| self.fingerprint_mismatch())
    }

    /// Names this table in a [`BifrostCatalogError::FingerprintMismatch`].
    fn fingerprint_mismatch(&self) -> BifrostCatalogError {
        BifrostCatalogError::FingerprintMismatch(self.binding.table_ref.fqn())
    }
}

/// Converts a definition's Iceberg schema the way the scan provider does.
///
/// # Errors
/// Returns the Iceberg error when the schema has no Arrow form.
fn arrow_schema(definition: &TableDefinition) -> Result<SchemaRef, BifrostCatalogError> {
    let schema: SchemaRef = Arc::new(iceberg::arrow::schema_to_arrow_schema(&definition.schema)?);
    Ok(crate::schema::promote_utf8_to_view(&schema))
}

impl BifrostCatalog {
    /// Return the physical Arrow schema a follower scan assignment must be
    /// built against for one tenant-qualified table.
    ///
    /// This is the provider's schema including managed columns, not the
    /// registered user schema. Both the assignment's projection closure and its
    /// fingerprint are derived from it, and the follower re-derives the same
    /// schema after resolution, so a caller that guesses either one is rejected.
    ///
    /// It is the Arrow form of the current definition's Iceberg schema, the
    /// same conversion the scan provider applies, so it answers from this
    /// node's cached registration and definition and issues no statement
    /// while both are warm.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::TableNotFound`] when the tenant does not
    /// own the registration, and a catalog error when the current definition
    /// cannot be loaded or its schema has no Arrow form.
    pub async fn assignment_schema(
        &self,
        table: &TableRef,
        tenant: DataTenantId,
    ) -> Result<SchemaRef, BifrostCatalogError> {
        self.registration(table, tenant).await?;
        arrow_schema(self.current_definition(table, tenant).await?.as_ref())
    }

    /// Resolves the registration of `binding` and proves it is the table a
    /// query pinned as `pinned`, for at most one statement.
    ///
    /// A UID this node already holds answers without one. Otherwise one cut
    /// read no older than `not_before` names the UID together with the
    /// metadata document, and the UID is kept so that a later publication,
    /// which drops only the cut, does not cost this node another read. The
    /// schema is not loaded: the returned table carries whatever reference to
    /// it was at hand.
    ///
    /// # Errors
    /// Returns [`BifrostCatalogError::TableNotFound`] when the tenant has no
    /// such registration or it carries another UID, and a catalog error when
    /// the cut cannot be read.
    pub async fn registered_table(
        self: &Arc<Self>,
        binding: TenantTableBinding,
        pinned: TableUid,
        not_before: Option<Instant>,
    ) -> Result<RegisteredTable, BifrostCatalogError> {
        let tenant = binding.tenant;
        let fqn = binding.table_ref.fqn();
        let key = (tenant, fqn.clone());
        let generation = self.current.fill_generation();
        let known = self.cached_uid(tenant, &fqn);
        let cut = if known.is_some() {
            self.cut_cache.get(
                tenant,
                &[CutTableRef {
                    namespace_name: &binding.logical_namespace,
                    table_name: &binding.table_name,
                }],
                not_before,
            )
        } else {
            Some(
                self.read_cut_cached_for_bindings(
                    tenant,
                    std::slice::from_ref(&binding.table_ref),
                    std::slice::from_ref(&binding),
                    not_before,
                )
                .await?,
            )
        };
        let cut = cut.as_ref().and_then(|cuts| cuts.first());
        let table_uid = known
            .or_else(|| cut.map(|cut| TableUid::from_bytes(cut.identity.table_uid)))
            .ok_or_else(|| BifrostCatalogError::TableNotFound(fqn.clone()))?;
        if known.is_none() {
            self.current.fill(generation, |entries| {
                entries
                    .registrations
                    .entry(key.clone())
                    .or_insert(RegistrationSlot::Identity(table_uid));
            });
        }
        if table_uid != pinned {
            return Err(BifrostCatalogError::TableNotFound(fqn));
        }
        let definition = self
            .current
            .get(|entries| entries.definitions.get(&key).map(Arc::clone));
        let reference = match (definition, cut) {
            (Some(definition), _) => SchemaReference::Definition(definition),
            (None, Some(cut)) if cut.identity.table_uid == *table_uid.as_bytes() => {
                SchemaReference::Metadata(cut.metadata_location.clone())
            }
            (None, _) => SchemaReference::Unread,
        };
        Ok(RegisteredTable {
            catalog: Some(Arc::clone(self)),
            binding,
            table_uid,
            not_before,
            reference,
            schema: OnceCell::new(),
            refreshed: OnceCell::new(),
        })
    }
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use secrecy::ExposeSecret as _;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::vala::ids::TableVersion;

    use super::super::production_pin_tests::{
        append_one_file, local_storage_owner, register_with_one_file,
    };
    use super::super::{
        CUT_CHANNEL, inject_metadata_not_found_for_test, reset_cut_reads_for_test,
        reset_metadata_reads_for_test,
    };
    use super::*;
    use crate::namespaces::BifrostNamespace;

    /// Catalog statements and metadata documents read since the last call.
    fn reads() -> (usize, usize) {
        (reset_cut_reads_for_test(), reset_metadata_reads_for_test())
    }

    /// Sends the cut notification naming `binding`'s table: as a publication's
    /// trigger does with no `suffix`, or as an edit does with its own.
    ///
    /// # Panics
    /// Panics when the notification cannot be sent.
    async fn notify(fixture: &PgFixture, binding: &TenantTableBinding, suffix: &str) {
        let (tenant, namespace) = (binding.tenant, &binding.logical_namespace);
        sqlx::query("SELECT pg_catalog.pg_notify($1, $2)")
            .bind(CUT_CHANNEL)
            .bind(format!(
                "{tenant}|{namespace}|{}{suffix}",
                binding.table_name
            ))
            .execute(fixture.vala_postgres().pool())
            .await
            .expect("the notification is sent");
    }

    /// Waits until `catalog` has handled every notification sent before this
    /// call, by sending one more for a table named `marker` and watching the
    /// entry planted for it go.
    ///
    /// # Panics
    /// Panics when the notification cannot be sent or is never handled.
    async fn settle(fixture: &PgFixture, catalog: &BifrostCatalog, marker: &str) {
        let tenant = fixture.data_tenant_id();
        let table = TableRef::new(BifrostNamespace::Datasets, marker);
        let binding =
            TenantTableBinding::resolve((tenant, table.clone())).expect("a marker binding");
        let generation = catalog.current.fill_generation();
        catalog.current.fill(generation, |entries| {
            entries.registrations.insert(
                (tenant, table.fqn()),
                RegistrationSlot::Identity(TableUid::from_bytes([9; 16])),
            );
        });
        assert!(catalog.cached_uid(tenant, &table.fqn()).is_some());
        let suffix = vala_sql::queries::oracle_reader_authority::DEFINITION_CHANGE_SUFFIX;
        notify(fixture, &binding, suffix).await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while catalog.cached_uid(tenant, &table.fqn()).is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the marker is handled");
    }

    /// A node that never writes the table and one that does, over one database.
    ///
    /// The idle one only listens, as a Scribe that ingests nothing of the table
    /// does.
    struct IdleReader {
        /// Database both nodes share.
        fixture: PgFixture,
        /// Warehouse both nodes read, removed on drop.
        _warehouse: tempfile::TempDir,
        /// Node that registers, publishes and edits the table.
        writer: Arc<BifrostCatalog>,
        /// Node under test.
        idle: Arc<BifrostCatalog>,
        /// Ends the idle node's listener.
        shutdown: tokio_util::sync::CancellationToken,
        /// The idle node's listener.
        watching: tokio::task::JoinHandle<()>,
        /// Table both nodes resolve.
        table: TableRef,
        /// Its binding.
        binding: TenantTableBinding,
        /// UID it is registered under.
        pinned: TableUid,
    }

    impl IdleReader {
        /// Registers one table with one published file and waits until the
        /// idle node listens and holds nothing of it.
        ///
        /// # Panics
        /// Panics when the fixture cannot start or the listener never does.
        async fn start() -> Self {
            let fixture = PgFixture::start().await.expect("postgres fixture starts");
            let warehouse = tempfile::tempdir().expect("warehouse directory");
            let catalog = async || {
                BifrostCatalog::new(
                    fixture.catalog_dsn().expose_secret(),
                    local_storage_owner(warehouse.path()),
                    fixture.vala_postgres().clone(),
                )
                .await
                .map(Arc::new)
                .expect("the catalog builds")
            };
            let (writer, idle) = (catalog().await, catalog().await);
            let shutdown = tokio_util::sync::CancellationToken::new();
            let watching = {
                let (idle, shutdown) = (Arc::clone(&idle), shutdown.clone());
                tokio::spawn(async move { idle.watch_cuts(shutdown).await })
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while idle.current.fill_generation().is_none() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the idle node listens");
            let tenant = fixture.data_tenant_id();
            let table = TableRef::new(BifrostNamespace::Datasets, "idle_reader");
            let binding = register_with_one_file(&writer, tenant, &table).await;
            let pinned = writer.table_uid(&table, tenant).await.expect("a UID");
            settle(&fixture, &idle, "registered").await;
            Self {
                fixture,
                _warehouse: warehouse,
                writer,
                idle,
                shutdown,
                watching,
                table,
                binding,
                pinned,
            }
        }

        /// Resolves the table on the idle node for a query that pinned `uid`.
        ///
        /// # Errors
        /// Returns the resolution's own error.
        async fn resolve(&self, uid: TableUid) -> Result<RegisteredTable, BifrostCatalogError> {
            self.idle
                .registered_table(self.binding.clone(), uid, None)
                .await
        }

        /// The fingerprint a leader on the writing node signs now.
        ///
        /// # Panics
        /// Panics when the writer cannot load its schema.
        async fn fingerprint(&self) -> String {
            let tenant = self.binding.tenant;
            let schema = self.writer.assignment_schema(&self.table, tenant).await;
            let schema = schema.expect("the writer's schema");
            hex::encode(SchemaFingerprint::from_arrow_schema(&schema).as_ref())
        }

        /// Drops everything the idle node caches of the table.
        fn forget(&self) {
            self.idle.evict_cut(self.binding.tenant, &self.table);
            self.idle
                .evict_current_definition(&self.table, self.binding.tenant);
        }

        /// Adds one nullable column through the writing node and waits until
        /// the idle node has heard of it.
        ///
        /// # Panics
        /// Panics when the edit does not commit or is never heard of.
        async fn edit(&self) {
            let tenant = self.binding.tenant;
            let note = arrow::datatypes::Field::new("note", arrow::datatypes::DataType::Utf8, true);
            self.writer
                .alter_table(
                    tenant,
                    &self.table,
                    crate::catalog::TableAlteration {
                        expected_table_version: TableVersion::INITIAL,
                        physical_layout: wyrd_spec::vala::api::PhysicalLayoutEdit::default(),
                        add_columns: vec![note],
                        rename_columns: Vec::new(),
                    },
                )
                .await
                .expect("the edit commits");
            self.writer.evict_current_definition(&self.table, tenant);
            settle(&self.fixture, &self.idle, "edited").await;
        }
    }

    /// A node that never writes a table resolves it for one statement at most,
    /// keeps its UID through an ordinary publication, and loads a schema once,
    /// only when one is asked for. Another UID is refused without a document.
    ///
    /// # Panics
    /// Panics when a step reads more than it may or accepts another table.
    #[test]
    fn a_pinned_table_resolves_for_at_most_one_statement() {
        wyrd_runtime::runtime().block_on(async {
            let node = IdleReader::start().await;
            let (idle, tenant, pinned) = (&node.idle, node.binding.tenant, node.pinned);
            let fqn = node.table.fqn();
            let first = node.fingerprint().await;

            // Cold: one statement names the UID and the document, which is read
            // once, for the first schema.
            reads();
            let cold = node.resolve(pinned).await.expect("the cold table resolves");
            assert_eq!(reads(), (1, 0));
            for documents in [1, 0] {
                cold.schema(&first).await.expect("the schema matches");
                assert_eq!(reads(), (0, documents));
            }
            node.resolve(pinned).await.expect("the warm table resolves");
            assert_eq!(reads(), (0, 0));

            // The UID alone answers no request for the rest of the row, and
            // does not replace that row once it is read.
            assert!(idle.cached_registration(tenant, &fqn).is_none());
            idle.table_registration(&node.table, tenant)
                .await
                .expect("the registration is read in full");
            idle.evict_cut(tenant, &node.table);
            node.resolve(pinned)
                .await
                .expect("the known table resolves");
            assert!(idle.cached_registration(tenant, &fqn).is_some());
            idle.evict_current_definition(&node.table, tenant);
            node.resolve(pinned)
                .await
                .expect("the table resolves again");

            // An ordinary publication drops the cut and leaves the UID: the
            // table resolves for nothing, and its first schema reads one cut
            // that concurrent fragments share.
            append_one_file(&node.writer, &node.binding, "later.parquet").await;
            notify(&node.fixture, &node.binding, "").await;
            settle(&node.fixture, idle, "published").await;
            reads();
            let known = node.resolve(pinned).await.expect("the table resolves");
            assert!(matches!(known.reference, SchemaReference::Unread));
            assert_eq!(reads(), (0, 0));
            let (left, right) = tokio::join!(known.schema(&first), known.schema(&first));
            assert!(left.is_ok() && right.is_ok());
            assert_eq!(reads(), (1, 1));

            // Another UID is refused before its document is opened, with the
            // UID known or not.
            for statements in [0, 1] {
                assert!(matches!(
                    node.resolve(TableUid::from_bytes([1; 16])).await,
                    Err(BifrostCatalogError::TableNotFound(_))
                ));
                assert_eq!(reads(), (statements, 0));
                node.forget();
            }
        });
    }

    /// An edit drops the UID, and a query that pinned the edit reads once past
    /// what its table was resolved from. That forced read accepts the matching
    /// schema of the same UID, no second mismatch, and no replacement table.
    ///
    /// # Panics
    /// Panics when a stale fact is reused, a further read is made, or another
    /// table or schema is accepted.
    #[test]
    fn a_fingerprint_mismatch_reads_one_fresh_cut() {
        wyrd_runtime::runtime().block_on(async {
            let node = IdleReader::start().await;
            let first = node.fingerprint().await;
            let before = node.resolve(node.pinned).await.expect("the table resolves");
            before.schema(&first).await.expect("the old schema");
            let fqn = node.table.fqn();
            assert!(node.idle.cached_uid(node.binding.tenant, &fqn).is_some());
            node.edit().await;
            assert!(node.idle.cached_uid(node.binding.tenant, &fqn).is_none());
            let edited = node.fingerprint().await;
            assert_ne!(edited, first);

            reads();
            for statements in [1, 0] {
                before.schema(&edited).await.expect("the edited schema");
                assert_eq!(reads().0, statements);
            }
            let mismatched = before.schema("another").await;
            assert!(matches!(
                mismatched.as_ref().map_err(Arc::as_ref),
                Err(BifrostCatalogError::FingerprintMismatch(_))
            ));
            assert_eq!(reads(), (0, 0));

            // A table replaced since it was resolved is refused before its
            // document is opened, although the schema would match, and a
            // document that cannot be read fails: on a first read and on the
            // forced one alike. The table keeps that failure, so neither
            // concurrent nor later callers read again.
            let first_read = OnceCell::new;
            let forced_read =
                || OnceCell::new_with(Some(Ok(Arc::new(arrow::datatypes::Schema::empty()))));
            let another = TableUid::from_bytes([1; 16]);
            for (schema, table_uid) in [
                (first_read(), another),
                (forced_read(), another),
                (first_read(), node.pinned),
                (forced_read(), node.pinned),
            ] {
                node.forget();
                let failing = RegisteredTable {
                    catalog: Some(Arc::clone(&node.idle)),
                    binding: node.binding.clone(),
                    table_uid,
                    not_before: None,
                    reference: SchemaReference::Unread,
                    schema,
                    refreshed: OnceCell::new(),
                };
                let replaced = table_uid == another;
                // One missing document: a second read would succeed.
                inject_metadata_not_found_for_test(usize::from(!replaced));
                reads();
                let (left, right) = tokio::join!(failing.schema(&edited), failing.schema(&edited));
                let later = failing.schema(&edited).await;
                for outcome in [left, right, later] {
                    let error = outcome.expect_err("the schema does not load");
                    match *error {
                        BifrostCatalogError::TableNotFound(_) => assert!(replaced),
                        BifrostCatalogError::Iceberg(_) => assert!(!replaced),
                        ref other => panic!("the schema failed with {other:?}"),
                    }
                }
                assert_eq!(reads(), (1, 0));
            }
        });
    }

    /// Without a listener nothing is reused: every resolution reads one cut,
    /// and its schema none.
    ///
    /// # Panics
    /// Panics when a resolution reuses an unwatched fact or reads twice.
    #[test]
    fn a_node_that_lost_its_listener_reuses_no_identity() {
        wyrd_runtime::runtime().block_on(async {
            let mut node = IdleReader::start().await;
            let fingerprint = node.fingerprint().await;
            node.resolve(node.pinned).await.expect("the table resolves");
            let fqn = node.table.fqn();
            assert!(node.idle.cached_uid(node.binding.tenant, &fqn).is_some());
            node.shutdown.cancel();
            (&mut node.watching).await.expect("the listener ends");
            node.idle.current.reset(false);
            node.idle.cut_cache.reset(false);
            reads();
            for _ in 0..2 {
                let table = node.resolve(node.pinned).await.expect("it resolves");
                assert_eq!(reads(), (1, 0));
                table
                    .schema(&fingerprint)
                    .await
                    .expect("the schema matches");
                assert_eq!(reads().0, 0);
            }
        });
    }
}
