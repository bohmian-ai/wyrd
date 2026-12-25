//! Durable local staging — the runs and claim records that let the WAL retire.
//!
//! A frozen memtable bucket is the only copy of its rows outside the WAL. The
//! WAL segments behind it may be retired exactly once something else holds
//! those rows durably *and* can serve them to a reader. That "something else"
//! is a staged member: one or more fsynced local sorted Parquet runs whose
//! footers carry every fact recovery needs — the complete assembly key, the
//! generation ordinal, the WAL range, the member's rows and raw bytes — as one
//! [`StagedMemberFacts`] value under [`KEY_STAGED_MEMBER`]. There is no
//! separate per-member record file.
//!
//! Membership of a claim is the one durable lifecycle fact, and it lives in
//! one claim record per claim, written and synced at formation (before any
//! merge) and again at commit. Members never change on disk between staging
//! and retirement.
//!
//! Recovery joins the two:
//!
//! - **A member is valid only when it is complete.** Every run's footer must
//!   read, name the same facts, and together hold exactly the member's rows. A
//!   member with a torn or missing run footer is discarded: its WAL cannot
//!   have retired, because retirement waits for the member's runs and
//!   directories to sync, so replay restores its rows.
//! - **A run named by no claim is Ready.** A claim without a commit resumes
//!   under its original identity, and every member it names must be complete;
//!   a missing or torn one stops startup rather than publishing fewer rows than
//!   the claim owns. A committed claim's survivors are retired.
//! - **A direct claim publishes a target-size generation without a run.** Its
//!   record carries the member's facts and object base instead. Committed, or
//!   reconciled from its durable publication manifest, its WAL range is
//!   folded; otherwise its record is a floor like a torn member, and replay
//!   restores its rows.
//! - **Anything it does not understand fails closed.** An unreadable claim
//!   record, an unknown version, or facts that contradict their directory stop
//!   startup with the WAL still authoritative.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wyrd_spec::ids::DataTenantId;
use wyrd_spec::vala::api::PhysicalPartitionWire;

use crate::catalog::PhysicalPartition;
use crate::catalog::TableRef;
use crate::schema::fingerprint::SchemaFingerprint;
use crate::scribe::assembly::{ReadyMember, ScribeAssemblyKey, StagedMemberId, StagingClaimId};
use crate::scribe::hot_source::{RunFooter, RunFooters};
use crate::stream_identity::{NodeId, StreamIdentity, WriterEpoch};
use wyrd_spec::vala::ids::TableVersion;

/// Footer key carrying a staged run's [`StagedMemberFacts`] as JSON.
pub const KEY_STAGED_MEMBER: &str = "wyrd.bifrost.staged_member";
/// Only staged-member facts version this server reads or writes.
const STAGED_FACTS_VERSION: u16 = 1;
/// Only claim-record version this server reads or writes.
const CLAIM_RECORD_VERSION: u16 = 1;
/// Largest claim record accepted during fail-closed recovery.
const MAX_CLAIM_RECORD_BYTES: u64 = 1024 * 1024;
/// Prefix of every claim record file inside a key directory.
const CLAIM_RECORD_PREFIX: &str = "claim-";
/// Suffix of a complete claim record.
const CLAIM_RECORD_SUFFIX: &str = ".json";
/// Suffix of the incomplete claim record a crash may leave behind.
const CLAIM_TEMPORARY_SUFFIX: &str = ".json.tmp";
/// Suffix of a member directory whose runs are written but not yet
/// registered; recovery deletes it, because the WAL still holds its rows.
const PENDING_MEMBER_SUFFIX: &str = ".pending";
/// Rows decoded by the bounded preflight that proves a run is readable.
const PREFLIGHT_BATCH_ROWS: usize = 1_024;

/// Why the staged namespace refused a write, a read, or a recovery.
#[derive(Debug, thiserror::Error)]
pub enum HotStageError {
    /// Local durable IO failed.
    #[error("Scribe staged namespace failed to {operation}: {detail}")]
    Io {
        /// Operation being attempted.
        operation: &'static str,
        /// Underlying failure detail, without payload or credential content.
        detail: String,
    },
    /// A claim record or a run's member facts could not be encoded or decoded.
    #[error("Scribe staged file `{name}` is not readable: {detail}")]
    Malformed {
        /// File name, without its absolute path.
        name: String,
        /// Decoding failure detail.
        detail: String,
    },
    /// A claim record or run declared a version this server does not implement.
    #[error(
        "Scribe staged file `{name}` declares version {found}, but this server reads only version {expected}. \
         Start the server binary that wrote this staging volume, or retire the volume with its WAL intact."
    )]
    UnknownVersion {
        /// File name, without its absolute path.
        name: String,
        /// Version the file declared.
        found: u16,
        /// Version this server implements.
        expected: u16,
    },
    /// Staged facts contradict each other, their location, or their claim.
    #[error("Scribe staged file `{name}` is not a valid member: {detail}")]
    Invalid {
        /// File or directory name, without its absolute path.
        name: String,
        /// What made the staged state invalid.
        detail: String,
    },
    /// A claim without a commit names a member that is not complete on disk.
    #[error(
        "Scribe staging claim {claim} names member shard {shard} generation {generation}, whose runs are missing or torn"
    )]
    MissingMember {
        /// Claim identity naming the member.
        claim: String,
        /// Shard of the missing member.
        shard: u16,
        /// Generation of the missing member.
        generation: u64,
    },
    /// A read named a member the staged namespace does not hold complete.
    #[error("Scribe staged member shard {shard} generation {generation} is not staged")]
    UnknownMember {
        /// Shard named by the caller.
        shard: u16,
        /// Generation named by the caller.
        generation: u64,
    },
}

/// Builds an IO error closure naming the operation that failed.
fn stage_io(operation: &'static str) -> impl Fn(std::io::Error) -> HotStageError {
    move |error| HotStageError::Io {
        operation,
        detail: error.to_string(),
    }
}

/// One inclusive WAL range a staged member or published claim covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedLsnRange {
    /// Inclusive first WAL position.
    pub min: u64,
    /// Inclusive final WAL position.
    pub max: u64,
}

/// Durable facts of one staged member, stamped into every one of its runs.
///
/// Everything the ready index, the live-tail reader, and WAL retirement need is
/// here, because at recovery time the runs are all there is: the memtable is
/// gone and the WAL behind the member may already have been retired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedMemberFacts {
    /// Closed format version validated before any other field is trusted.
    version: u16,
    /// Tenant owning every row of the member; the system owner only for the
    /// audit log, which [`Self::assembly_key`] enforces on recovery.
    tenant: DataTenantId,
    /// Canonical `<namespace>.<name>` the member belongs to.
    table_fqn: String,
    /// Lowercase hex physical-schema fingerprint the runs were encoded against.
    schema_fingerprint: String,
    /// Table version the rows were accepted under, which recovery resolves
    /// through the catalog's retained definition, never the current one.
    table_version: TableVersion,
    /// Exact physical partition of every row.
    partition: PhysicalPartitionWire,
    /// Node whose staging volume holds the runs.
    node_id: Uuid,
    /// Fenced writer epoch whose LSN stream produced the rows.
    writer_epoch: i64,
    /// Shard that froze the member.
    shard: u16,
    /// Generation ordinal of that shard.
    generation: u64,
    /// Inclusive WAL range the member covers.
    wal_range: StagedLsnRange,
    /// Rows across every run of the member, which is what proves a recovered
    /// member complete: a missing trailing run leaves fewer.
    rows: u64,
    /// Uncompressed Arrow bytes the member's rows held in the memtable, which
    /// the assembler's size target counts.
    raw_bytes: u64,
    /// Instant the member was staged, which orders dwell after a restart.
    ready_at: DateTime<Utc>,
    /// The member's accepted ingress by acceptance instant and source, computed
    /// before encoding; `None` for a table the meter excludes and for a run
    /// staged before metering began, which contributes no backfill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    usage: Option<crate::usage::UsageSummary>,
}

impl StagedMemberFacts {
    /// Describes one member about to be encoded.
    ///
    /// The facts are built from the assembly key so the member's compatibility
    /// scope and the key the ready index uses can never disagree.
    #[must_use]
    pub fn new(
        key: &ScribeAssemblyKey,
        member: StagedMemberId,
        wal_range: StagedLsnRange,
        rows: u64,
        raw_bytes: u64,
        ready_at: DateTime<Utc>,
    ) -> Self {
        Self {
            version: STAGED_FACTS_VERSION,
            tenant: key.tenant(),
            table_fqn: key.table().fqn(),
            schema_fingerprint: hex(&key.schema_fingerprint().0),
            table_version: key.table_version(),
            partition: key.partition().to_wire(),
            node_id: key.node_id().as_uuid(),
            writer_epoch: key.writer_epoch().as_i64(),
            shard: member.shard(),
            generation: member.generation(),
            wal_range,
            rows,
            raw_bytes,
            ready_at,
            usage: None,
        }
    }

    /// Attaches the member's metered ingress, which recovery restores with
    /// the run's seal so a crash never recounts or loses it.
    #[must_use]
    pub fn with_usage(mut self, usage: Option<crate::usage::UsageSummary>) -> Self {
        self.usage = usage;
        self
    }

    /// Returns the member's metered ingress, if it was metered.
    #[must_use]
    pub const fn usage(&self) -> Option<&crate::usage::UsageSummary> {
        self.usage.as_ref()
    }

    /// Reads and version-checks the facts one run's seal carries.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Invalid`] when the seal carries no facts,
    /// [`HotStageError::Malformed`] when they do not decode, and
    /// [`HotStageError::UnknownVersion`] for another version.
    fn from_seal(name: &str, seal: &crate::vortex::VortexSeal) -> Result<Self, HotStageError> {
        let Some(value) = seal.identity().staged_member.as_deref() else {
            return Err(HotStageError::Invalid {
                name: name.to_owned(),
                detail: "a staged run must carry its member facts".to_owned(),
            });
        };
        let facts: Self =
            serde_json::from_str(value).map_err(|error| HotStageError::Malformed {
                name: name.to_owned(),
                detail: error.to_string(),
            })?;
        if facts.version != STAGED_FACTS_VERSION {
            return Err(HotStageError::UnknownVersion {
                name: name.to_owned(),
                found: facts.version,
                expected: STAGED_FACTS_VERSION,
            });
        }
        if facts.wal_range.min > facts.wal_range.max {
            return Err(HotStageError::Invalid {
                name: name.to_owned(),
                detail: "the recorded WAL range is reversed".to_owned(),
            });
        }
        Ok(facts)
    }

    /// Returns the member's immutable identity.
    #[must_use]
    pub const fn member(&self) -> StagedMemberId {
        StagedMemberId::new(self.shard, self.generation)
    }

    /// Returns the inclusive WAL range the member covers.
    #[must_use]
    pub const fn wal_range(&self) -> StagedLsnRange {
        self.wal_range
    }

    /// Rebuilds the assembly key this member belongs to.
    ///
    /// Recovery has only the runs, so the key is reconstructed from their
    /// recorded fields rather than from a live catalog lookup: a member staged
    /// under one table version must not silently merge into a claim written
    /// under another.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Invalid`] when the table name, fingerprint, or
    /// partition are not the canonical forms this server writes, or the system
    /// owner stages anything but the audit log.
    pub fn assembly_key(&self, name: &str) -> Result<ScribeAssemblyKey, HotStageError> {
        let invalid = |detail: String| HotStageError::Invalid {
            name: name.to_owned(),
            detail,
        };
        let table = TableRef::parse_fqn(&self.table_fqn).ok_or_else(|| {
            invalid(format!(
                "`{}` is not a canonical table name",
                self.table_fqn
            ))
        })?;
        if self.tenant == DataTenantId::SYSTEM_OWNER && !table.system_owned() {
            return Err(invalid(format!(
                "the system owner cannot stage `{}`",
                self.table_fqn
            )));
        }
        let schema_fingerprint =
            SchemaFingerprint(unhex(&self.schema_fingerprint).ok_or_else(|| {
                invalid("schema fingerprint is not a 32-byte hex digest".to_owned())
            })?);
        let partition = PhysicalPartition::from_wire(&self.partition)
            .map_err(|error| invalid(format!("partition is invalid: {error}")))?;
        Ok(ScribeAssemblyKey::new(
            self.tenant,
            table,
            schema_fingerprint,
            self.table_version,
            partition,
            StreamIdentity::new(
                NodeId::new(self.node_id),
                WriterEpoch::new(self.writer_epoch),
            ),
        ))
    }
}

/// One complete staged member and where its runs live.
#[derive(Debug, Clone)]
pub struct StagedMember {
    /// Assembly key rebuilt from the runs' facts.
    key: ScribeAssemblyKey,
    /// Facts every run of the member carries.
    facts: StagedMemberFacts,
    /// Absolute run paths, in sort order.
    runs: Vec<PathBuf>,
    /// The runs' footers, in run order.
    footers: Vec<RunFooter>,
    /// Summed encoded bytes of every run on disk.
    encoded_bytes: u64,
}

impl StagedMember {
    /// Returns the assembly key the member may be claimed under.
    #[must_use]
    pub const fn key(&self) -> &ScribeAssemblyKey {
        &self.key
    }

    /// Returns the member's immutable identity.
    #[must_use]
    pub const fn member(&self) -> StagedMemberId {
        self.facts.member()
    }

    /// Returns the inclusive WAL range the member covers.
    #[must_use]
    pub const fn wal_range(&self) -> StagedLsnRange {
        self.facts.wal_range
    }

    /// Returns the summed encoded bytes of the member's runs.
    #[must_use]
    pub const fn encoded_bytes(&self) -> u64 {
        self.encoded_bytes
    }

    /// Returns absolute paths to the member's runs, in sort order.
    ///
    /// These paths never leave Scribe: the live-tail service reads them and
    /// returns bounded Arrow batches, and Oracle receives rows rather than a
    /// filesystem handle.
    #[must_use]
    pub fn run_paths(&self) -> &[PathBuf] {
        &self.runs
    }

    /// Returns the runs' footers, which size a scan of the runs.
    #[must_use]
    pub fn footers(&self) -> RunFooters {
        RunFooters::new(self.footers.clone())
    }

    /// Returns the member's metered ingress, if it was metered.
    #[must_use]
    pub const fn usage(&self) -> Option<&crate::usage::UsageSummary> {
        self.facts.usage()
    }

    /// Projects the member into the value the ready index orders and claims.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Invalid`] when the member carries no raw
    /// bytes, encoded bytes, or rows, which cannot describe a frozen nonempty
    /// bucket.
    pub fn ready_member(&self) -> Result<ReadyMember, HotStageError> {
        let oldest_usage_at = self.facts.usage().and_then(|summary| {
            summary
                .entries
                .iter()
                .map(|entry| entry.accepted_at_micros)
                .min()
                .and_then(DateTime::from_timestamp_micros)
        });
        ReadyMember::new(
            self.member(),
            self.facts.raw_bytes,
            self.encoded_bytes,
            self.facts.rows,
            self.facts.ready_at,
        )
        .map(|member| member.with_oldest_usage_at(oldest_usage_at))
        .map_err(|error| HotStageError::Invalid {
            name: KEY_STAGED_MEMBER.to_owned(),
            detail: error.to_string(),
        })
    }
}

/// What one member directory holds.
enum MemberScan {
    /// Every run is present, readable, and together holds the member's rows.
    Complete(StagedMember),
    /// The member is not complete. `facts` is what any readable run names,
    /// which is enough to fold its WAL range during retirement.
    Torn {
        /// Key and facts from the first readable run, when any run reads.
        facts: Option<(ScribeAssemblyKey, StagedMemberFacts)>,
    },
}

/// The commit facts a claim record carries once its fenced commit landed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimCommit {
    /// Commit key of the fenced `file_list` transaction.
    pub file_list_commit_key: String,
    /// Object identities the claim published, in artifact-ordinal order.
    pub published_object_identities: Vec<String>,
}

/// The one member a direct claim publishes straight from the memtable.
///
/// A direct claim has no run on the volume, so its record is the only local
/// evidence of the member's WAL range and of where its objects were sealed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectMember {
    /// Facts a run of the member would carry in its footer.
    pub facts: StagedMemberFacts,
    /// Object base the claim's objects are sealed and manifested under.
    pub object_base: String,
}

impl DirectMember {
    /// Whether `other` is this member re-formed by a retry: every durable fact
    /// and the object base agree, and only the ready instant may differ.
    fn is_retry_of(&self, other: &Self) -> bool {
        let mut facts = other.facts.clone();
        facts.ready_at = self.facts.ready_at;
        self.facts == facts && self.object_base == other.object_base
    }
}

/// One member a claim record names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ClaimMemberRef {
    /// Shard that froze the member.
    shard: u16,
    /// Generation ordinal of that shard.
    generation: u64,
}

/// The durable record of one claim's membership and, once committed, its
/// publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimRecord {
    /// Closed format version validated before any other field is trusted.
    version: u16,
    /// Deterministic claim identity, as lowercase hex.
    claim_id: String,
    /// Members the claim owns, in claim order.
    members: Vec<ClaimMemberRef>,
    /// The fenced commit, once it landed.
    commit: Option<ClaimCommit>,
    /// The member a direct claim publishes without a local run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    direct: Option<DirectMember>,
    /// True once a direct claim's published objects are committed in
    /// `vala.file_list` and folded into the shard manifest, while its metered
    /// [`UsageSummary`](crate::usage::UsageSummary) still awaits emitter
    /// acknowledgement before the claim record can be deleted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    usage_pending: bool,
}

/// Recovery disposition of one persisted direct-claim record.
enum DirectClaimRecovery {
    /// Already committed (or reconciled with no usage owed); fold its WAL floor
    /// and retire the claim record.
    Published {
        /// Assembly key the direct claim published under.
        key: ScribeAssemblyKey,
        /// Member facts carrying the WAL floor to fold.
        facts: StagedMemberFacts,
    },
    /// Objects are published and WAL floor must fold, while metered usage still
    /// awaits emitter acknowledgement.
    PendingUsage {
        /// Assembly key the direct claim published under.
        key: ScribeAssemblyKey,
        /// Member facts carrying the WAL floor to fold.
        facts: StagedMemberFacts,
        /// Retained usage payload kept alive until acknowledged.
        pending: Box<PendingDirectUsage>,
    },
    /// Claim was never published; let WAL replay re-ingest it and retire the
    /// incomplete claim record.
    Unpublished {
        /// Staged member identity whose WAL floor stays unfolded.
        member: StagedMemberId,
    },
}

impl ClaimRecord {
    /// Builds the record of one claim's membership.
    ///
    /// A direct claim names exactly its one member, so `members` is ignored
    /// when `direct` is present.
    fn new(
        claim: StagingClaimId,
        members: &[StagedMemberId],
        direct: Option<&DirectMember>,
        commit: Option<ClaimCommit>,
    ) -> Self {
        let direct_member = direct.map(|direct| [direct.facts.member()]);
        let members = direct_member.as_ref().map_or(members, |member| &member[..]);
        Self {
            version: CLAIM_RECORD_VERSION,
            claim_id: claim.to_string(),
            members: members
                .iter()
                .map(|member| ClaimMemberRef {
                    shard: member.shard(),
                    generation: member.generation(),
                })
                .collect(),
            commit,
            direct: direct.cloned(),
            usage_pending: false,
        }
    }

    /// Returns the members the claim owns, in claim order.
    #[must_use]
    pub fn members(&self) -> Vec<StagedMemberId> {
        self.members
            .iter()
            .map(|member| StagedMemberId::new(member.shard, member.generation))
            .collect()
    }

    /// Returns the fenced commit, once it landed.
    #[must_use]
    pub const fn commit(&self) -> Option<&ClaimCommit> {
        self.commit.as_ref()
    }
}

/// One committed direct claim whose published data is already durable in
/// `vala.file_list` (and folded into the shard manifest), while its metered
/// [`crate::usage::UsageSummary`] awaits acknowledgement by the usage emitter.
#[derive(Debug, Clone)]
pub struct PendingDirectUsage {
    /// Assembly key identifying tenant, table, node, and writer epoch.
    pub key: ScribeAssemblyKey,
    /// Claim identity of the durable claim record on disk.
    pub claim: StagingClaimId,
    /// Direct member facts and object base retained until usage acknowledges.
    pub direct: DirectMember,
    /// Non-empty metered usage summary to emit under the deterministic delivery id.
    pub usage: crate::usage::UsageSummary,
}

/// One claim without a commit that recovery resumes under its identity.
#[derive(Debug)]
pub struct RecoveredClaim {
    /// The claim's original identity.
    pub claim: StagingClaimId,
    /// Every member it names, complete, in claim order.
    pub members: Vec<StagedMember>,
}

/// Everything recovery kept for one assembly key.
#[derive(Debug)]
pub struct RecoveredKey {
    /// Members named by no claim.
    pub ready: Vec<StagedMember>,
    /// Claims without a commit.
    pub claims: Vec<RecoveredClaim>,
    /// Committed direct claims whose metered usage still awaits acknowledgement.
    pub pending_direct_usage: Vec<PendingDirectUsage>,
}

/// Owner of the durable local staged-run namespace.
///
/// One directory per assembly key, one directory per member inside it holding
/// only that member's runs, and one record per claim beside them. The layout is
/// derived from the key digest rather than from tenant or table names so no
/// user-controlled string ever becomes a path component.
#[derive(Debug, Clone)]
pub struct ScribeHotStage {
    /// Root of the governed durable staging namespace.
    root: PathBuf,
    /// Key directories whose entry in `root` this process has synced.
    ///
    /// Key directories are created once and never removed, so one root sync
    /// per key makes every later member under it reachable after a crash.
    /// Clones share the set because they share the root.
    synced_keys: Arc<Mutex<HashSet<[u8; 32]>>>,
    /// Committed claim records, by key digest, whose members were removed
    /// after that key directory's last sync.
    ///
    /// A record may only go once its members' removal is durable, and the
    /// next sync of the key directory, by a member registering or a claim
    /// record landing, makes it so; the record is unlinked then, so
    /// retirement issues no fsync of its own. A record that outlives a crash
    /// names a committed claim, which recovery retires again.
    retired_records: Arc<Mutex<HashMap<[u8; 32], Vec<PathBuf>>>>,
    /// WAL root whose shard manifests receive a member's WAL range before the
    /// member is removed and at startup; `None` folds nothing.
    wal_root: Option<PathBuf>,
    /// Test seam entered before every fsync of a member's registration batch;
    /// an error fails that sync.
    #[cfg(test)]
    sync_probe: Option<SyncProbe>,
}

/// Test seam a registration fsync passes through before it syncs `path`.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct SyncProbe(pub(crate) Arc<SyncProbeFn>);

/// What a [`SyncProbe`] runs before a registration fsync of the given path.
#[cfg(test)]
type SyncProbeFn = dyn Fn(&Path) -> std::io::Result<()> + Send + Sync;

#[cfg(test)]
impl std::fmt::Debug for SyncProbe {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SyncProbe")
    }
}

impl ScribeHotStage {
    /// Binds the owner to one durable staging root.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            synced_keys: Arc::default(),
            retired_records: Arc::default(),
            wal_root: None,
            #[cfg(test)]
            sync_probe: None,
        }
    }

    /// Routes every fsync of a member's registration batch through `probe`
    /// first.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_sync_probe(mut self, probe: SyncProbe) -> Self {
        self.sync_probe = Some(probe);
        self
    }

    /// Folds every member's WAL range into the shard manifests under
    /// `wal_root` (see [`crate::scribe::manifest`]).
    ///
    /// Staging writes no manifest: a live member is itself the evidence that
    /// its WAL range is durable. A production stage must fold, or replay
    /// would restore the rows of a published member whose WAL outlived it.
    #[must_use]
    pub fn with_wal_root(mut self, wal_root: PathBuf) -> Self {
        self.wal_root = Some(wal_root);
        self
    }

    /// Raises each member's shard manifest to cover the member's WAL range.
    ///
    /// The watermark is folded per recorded shard and seal key: a shard staged
    /// its key's generations in order, so a member's range maximum covers every
    /// earlier member of that key on that shard, and never reaches another
    /// shard's members, which keep their own manifest.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Io`] when a shard does not fit the WAL header
    /// or a manifest cannot be advanced.
    async fn fold_into_manifests<'a>(
        &self,
        members: impl IntoIterator<Item = (&'a ScribeAssemblyKey, &'a StagedMemberFacts)>,
    ) -> Result<(), HotStageError> {
        let Some(wal_root) = &self.wal_root else {
            return Ok(());
        };
        let fold_io = |detail: String| HotStageError::Io {
            operation: "fold a staged WAL range into its manifest",
            detail,
        };
        let mut manifests: HashMap<PathBuf, (StreamIdentity, Vec<_>)> = HashMap::new();
        for (key, facts) in members {
            let stream = StreamIdentity::new(key.node_id(), key.writer_epoch());
            let shard = u8::try_from(facts.shard)
                .map_err(|_| fold_io("staged shard exceeds the WAL header width".to_owned()))?;
            manifests
                .entry(crate::scribe::replay::shard_manifest_path(
                    wal_root, stream, shard,
                ))
                .or_insert_with(|| (stream, Vec::new()))
                .1
                .push((
                    key.seal_key(),
                    crate::scribe::wal::WalLsn::new(facts.wal_range.max),
                ));
        }
        if manifests.is_empty() {
            return Ok(());
        }
        tokio::task::spawn_blocking(move || {
            manifests
                .into_iter()
                .try_for_each(|(path, (stream, watermarks))| {
                    crate::scribe::manifest::advance(&path, stream, watermarks)
                })
        })
        .await
        .map_err(|error| fold_io(error.to_string()))?
        .map_err(|error| fold_io(error.to_string()))
    }

    /// Returns the governed root every staged file lives under.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the directory holding every member and claim of one key.
    fn key_directory(&self, key: &ScribeAssemblyKey) -> PathBuf {
        self.root.join(hex(&key.digest()))
    }

    /// Returns the directory holding one member's runs.
    #[must_use]
    pub fn member_directory(&self, key: &ScribeAssemblyKey, member: StagedMemberId) -> PathBuf {
        self.key_directory(key)
            .join(format!("{}-{}", member.shard(), member.generation()))
    }

    /// Returns the directory a member's runs are written into before it
    /// registers.
    ///
    /// A later generation of a key encodes while an earlier one may not have
    /// written anything yet. Under its final name a complete member would be
    /// recovered as Ready and fold a watermark past the earlier generation's
    /// rows, which only the WAL holds. Under this name recovery deletes it.
    #[must_use]
    pub fn pending_member_directory(
        &self,
        key: &ScribeAssemblyKey,
        member: StagedMemberId,
    ) -> PathBuf {
        self.key_directory(key).join(format!(
            "{}-{}{PENDING_MEMBER_SUFFIX}",
            member.shard(),
            member.generation()
        ))
    }

    /// Names one member and makes its runs reachable after a crash.
    ///
    /// The pending directory takes the member's final name, and then the
    /// runs, the member directory, the key directory and, the first time this
    /// process stages under the key, the staging root are fsynced together,
    /// once. A crash inside that batch leaves the member torn or complete
    /// under its name: recovery discards a torn member, and every later
    /// generation of its shard with it, so the WAL, which has not retired,
    /// replays the rows. Callers register a key's generations in order, so a
    /// member under its final name implies every earlier generation
    /// registered first. A failed sync removes the member's directory so the
    /// retry encodes it again. This is the write half of the first durable
    /// boundary: after it returns, the member's rows survive without the WAL.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Io`] for any local durable IO failure.
    pub async fn publish_member(
        &self,
        key: &ScribeAssemblyKey,
        member: StagedMemberId,
        runs: &[PathBuf],
    ) -> Result<(), HotStageError> {
        let named = self.member_directory(key, member);
        tokio::fs::rename(self.pending_member_directory(key, member), &named)
            .await
            .map_err(stage_io("name a staged member"))?;
        let digest = key.digest();
        let first = !self
            .synced_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&digest);
        let mut paths = runs.to_vec();
        paths.push(named.clone());
        paths.push(self.key_directory(key));
        if first {
            paths.push(self.root.clone());
        }
        let retired = self.take_retired(digest);
        if let Err(error) = self.sync_together(paths).await {
            self.restore_retired(digest, retired);
            remove_directory(&named).await?;
            return Err(error);
        }
        if first {
            self.synced_keys
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(digest);
        }
        self.unlink_retired(digest, retired).await;
        Ok(())
    }

    /// Issues every fsync in `paths` at once and waits for all of them.
    ///
    /// Each sync runs on its own blocking thread, so the batch pays roughly
    /// one sync's latency rather than the sum, and each completed sync is
    /// counted in [`STAGE_FSYNCS_TOTAL`] on the caller's thread. Every sync is joined before the first error is
    /// returned, so a failed batch leaves no sync in flight.
    ///
    /// # Errors
    ///
    /// Returns the first [`HotStageError::Io`] of a failed sync.
    async fn sync_together(&self, paths: Vec<PathBuf>) -> Result<(), HotStageError> {
        let syncs = paths.into_iter().map(|path| {
            #[cfg(test)]
            let probe = self.sync_probe.clone();
            tokio::task::spawn_blocking(move || -> Result<(), HotStageError> {
                #[cfg(test)]
                if let Some(SyncProbe(probe)) = &probe {
                    probe(&path).map_err(stage_io("fsync a staged path"))?;
                }
                std::fs::File::open(&path)
                    .and_then(|file| file.sync_all())
                    .map_err(stage_io("fsync a staged path"))
            })
        });
        futures_util::future::join_all(syncs)
            .await
            .into_iter()
            .map(|joined| {
                let synced = joined.unwrap_or_else(|error| {
                    Err(HotStageError::Io {
                        operation: "fsync a staged path",
                        detail: error.to_string(),
                    })
                });
                if synced.is_ok() {
                    metrics::counter!(STAGE_FSYNCS_TOTAL).increment(1);
                }
                synced
            })
            .fold(Ok(()), Result::and)
    }

    /// Takes the retired records of the key whose directory is about to sync.
    fn take_retired(&self, digest: [u8; 32]) -> Vec<PathBuf> {
        self.retired_records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&digest)
            .unwrap_or_default()
    }

    /// Returns records to the key's retired set for its next directory sync.
    fn restore_retired(&self, digest: [u8; 32], records: Vec<PathBuf>) {
        if records.is_empty() {
            return;
        }
        self.retired_records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(digest)
            .or_default()
            .extend(records);
    }

    /// Unlinks retired records once a key-directory sync made their members'
    /// removal durable.
    ///
    /// The unlink itself needs no sync: a record that survives a crash only
    /// makes recovery retire its committed claim again. A record that cannot
    /// be unlinked waits for the key directory's next sync.
    async fn unlink_retired(&self, digest: [u8; 32], records: Vec<PathBuf>) {
        for record in records {
            match tokio::fs::remove_file(&record).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(
                        record = %record.display(),
                        %error,
                        "a retired staging claim record stays until its key directory syncs again"
                    );
                    self.restore_retired(digest, vec![record]);
                }
            }
        }
    }

    /// Fsyncs the staging root the first time this process stages under `key`.
    ///
    /// The key is marked only after the sync succeeds, so concurrent first
    /// publications may each sync the root but none returns before one sync
    /// completed. The set holds plain digests and every critical section is a
    /// single lookup or insert, so a poisoned lock is recovered rather than
    /// refused.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Io`] when the root cannot be opened or synced;
    /// the key stays unmarked so the next publication retries the sync.
    async fn sync_key_entry(&self, key: &ScribeAssemblyKey) -> Result<(), HotStageError> {
        let digest = key.digest();
        let synced = self
            .synced_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&digest);
        if !synced {
            fsync_directory(&self.root).await?;
            self.synced_keys
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(digest);
        }
        Ok(())
    }

    /// Records a claim's membership durably before any merge or upload.
    ///
    /// Membership is durable before the merge begins so an interrupted claim
    /// resumes as itself: the claim identity is derived from its member set,
    /// so a restart re-derives the same claim from the record. Forming an
    /// already formed claim with the same members is an idempotent replay; a
    /// record that names other members, or already names a commit, is a
    /// contradiction.
    ///
    /// A direct claim is formed before its member is even encoded: until it
    /// commits, its record is the floor that keeps recovery from folding a
    /// later generation of the shard past rows only the WAL holds. A retry
    /// re-forms over its own uncommitted record, whose facts differ only in
    /// the ready instant.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Invalid`] when an existing record contradicts
    /// the membership or the direct member's facts, and [`HotStageError::Io`] or
    /// [`HotStageError::Malformed`] for durable IO and decoding failures.
    pub async fn form_claim(
        &self,
        key: &ScribeAssemblyKey,
        claim: StagingClaimId,
        members: &[StagedMemberId],
        direct: Option<&DirectMember>,
    ) -> Result<(), HotStageError> {
        let record = ClaimRecord::new(claim, members, direct, None);
        match self.claim_record(key, claim).await? {
            Some(existing) if existing == record => Ok(()),
            Some(existing)
                if existing.commit.is_none()
                    && existing.members == record.members
                    && match (&existing.direct, direct) {
                        (Some(existing), Some(direct)) => existing.is_retry_of(direct),
                        (None, None) => true,
                        _ => false,
                    } =>
            {
                Ok(())
            }
            Some(_) => Err(HotStageError::Invalid {
                name: claim_record_name(claim),
                detail: "the claim is already recorded with other members or a commit".to_owned(),
            }),
            None if direct.is_some() => {
                // A key that only ever publishes directly has no member to
                // have created its directory, so the record creates it and
                // makes its entry in the root durable.
                tokio::fs::create_dir_all(self.key_directory(key))
                    .await
                    .map_err(stage_io("create a staged key directory"))?;
                self.write_claim_record(key, &record).await?;
                self.sync_key_entry(key).await
            }
            None => self.write_claim_record(key, &record).await,
        }
    }

    /// Marks a direct claim's published data as durable while keeping its
    /// claim record on disk until its metered usage is acknowledged.
    ///
    /// Folds the direct member's WAL range into the shard manifest first so
    /// WAL replay never republishes the already-committed rows across a later
    /// restart, even after the publication manifest has been cleaned up.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Io`] or [`HotStageError::Malformed`] when the
    /// manifest fold or durable record update fails.
    pub async fn mark_direct_usage_pending(
        &self,
        key: &ScribeAssemblyKey,
        claim: StagingClaimId,
        direct: &DirectMember,
    ) -> Result<(), HotStageError> {
        self.fold_into_manifests(std::iter::once((key, &direct.facts)))
            .await?;
        let mut record = ClaimRecord::new(claim, &[], Some(direct), None);
        record.usage_pending = true;
        self.write_claim_record(key, &record).await
    }

    /// Records a claim's fenced commit before any of its members is removed.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Io`] or [`HotStageError::Malformed`] when the
    /// record cannot be written durably.
    pub async fn commit_claim(
        &self,
        key: &ScribeAssemblyKey,
        claim: StagingClaimId,
        members: &[StagedMemberId],
        direct: Option<&DirectMember>,
        commit: ClaimCommit,
    ) -> Result<(), HotStageError> {
        self.write_claim_record(key, &ClaimRecord::new(claim, members, direct, Some(commit)))
            .await
    }

    /// Reads one claim's record, or `None` when none is durable.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Io`] when the record exists but cannot be
    /// read, and [`HotStageError::Malformed`] or
    /// [`HotStageError::UnknownVersion`] when it cannot be decoded.
    pub async fn claim_record(
        &self,
        key: &ScribeAssemblyKey,
        claim: StagingClaimId,
    ) -> Result<Option<ClaimRecord>, HotStageError> {
        let path = self.key_directory(key).join(claim_record_name(claim));
        match tokio::fs::metadata(&path).await {
            Ok(_) => read_claim_record(&path).await.map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(stage_io("stat a staging claim record")(error)),
        }
    }

    /// Writes one claim record atomically into its key directory.
    ///
    /// The record goes to a temporary name, is fsynced, renamed over the final
    /// name, and the key directory is fsynced so the rename is durable. That
    /// sync also makes earlier member removals durable, so the key's retired
    /// records are unlinked after it.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Io`] for any local durable IO failure and
    /// [`HotStageError::Malformed`] when the record cannot be encoded.
    async fn write_claim_record(
        &self,
        key: &ScribeAssemblyKey,
        record: &ClaimRecord,
    ) -> Result<(), HotStageError> {
        let directory = self.key_directory(key);
        let name = format!("{CLAIM_RECORD_PREFIX}{}", record.claim_id);
        let final_path = directory.join(format!("{name}{CLAIM_RECORD_SUFFIX}"));
        let temporary = directory.join(format!("{name}{CLAIM_TEMPORARY_SUFFIX}"));
        let bytes = serde_json::to_vec(record).map_err(|error| HotStageError::Malformed {
            name: name.clone(),
            detail: error.to_string(),
        })?;
        tokio::fs::write(&temporary, &bytes)
            .await
            .map_err(stage_io("write a staging claim record"))?;
        fsync_file(&temporary).await?;
        tokio::fs::rename(&temporary, &final_path)
            .await
            .map_err(stage_io("rename a staging claim record into place"))?;
        let digest = key.digest();
        let retired = self.take_retired(digest);
        if let Err(error) = fsync_directory(&directory).await {
            self.restore_retired(digest, retired);
            return Err(error);
        }
        self.unlink_retired(digest, retired).await;
        Ok(())
    }

    /// Reports whether any of `members` still has a directory on the volume.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Io`] when a directory cannot be inspected.
    pub async fn any_member_present(
        &self,
        key: &ScribeAssemblyKey,
        members: &[StagedMemberId],
    ) -> Result<bool, HotStageError> {
        for member in members {
            if tokio::fs::try_exists(self.member_directory(key, *member))
                .await
                .map_err(stage_io("inspect a staged member directory"))?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Removes a committed claim's members and then its record.
    ///
    /// Every surviving member's WAL range is first folded into its shard
    /// manifest, because the runs are the last evidence that range is durable
    /// and its WAL can outlive them; a direct claim's range is folded from
    /// `direct`, the only evidence it has. The member directories are removed,
    /// and the claim record stays until the key directory's next sync makes
    /// that removal durable (see `retired_records`): a record that survived a
    /// crash names a committed claim whose leftovers recovery retires again,
    /// while runs that outlived their record would become Ready and publish
    /// twice. Retirement itself issues no fsync. Members already gone are
    /// skipped; a retry whose record still awaits that sync leaves it waiting,
    /// and only a claim that never removed anything unlinks its record at
    /// once.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Io`] when a run cannot be read, a manifest
    /// cannot be advanced, or a directory or record cannot be removed, and the
    /// facts refusals of a member scan.
    ///
    /// # Cancellation
    ///
    /// Cancellation may leave some members, part of a member directory, or
    /// the record. The claim already committed, so the next attempt or
    /// startup retires the survivors again.
    pub async fn retire_claim(
        &self,
        key: &ScribeAssemblyKey,
        claim: StagingClaimId,
        members: &[StagedMemberId],
        direct: Option<&DirectMember>,
    ) -> Result<(), HotStageError> {
        let directory = self.key_directory(key);
        let mut facts: Vec<_> = direct
            .map(|direct| (key.clone(), direct.facts.clone()))
            .into_iter()
            .collect();
        for member in members {
            let member_directory = self.member_directory(key, *member);
            if let Some(found) = scan_member_blocking(member_directory).await?.facts() {
                facts.push(found);
            }
        }
        self.fold_into_manifests(facts.iter().map(|(key, facts)| (key, facts)))
            .await?;
        let mut removed = false;
        for member in members {
            removed |= remove_directory(&self.member_directory(key, *member)).await?;
        }
        let record = directory.join(claim_record_name(claim));
        let digest = key.digest();
        let awaiting_sync = self
            .retired_records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&digest)
            .is_some_and(|records| records.contains(&record));
        if awaiting_sync {
            return Ok(());
        }
        if removed {
            self.restore_retired(digest, vec![record]);
            return Ok(());
        }
        match tokio::fs::remove_file(record).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(stage_io("remove a retired staging claim record")(error)),
        }
    }

    /// Reports whether one member's directory already holds its complete runs.
    ///
    /// The stager asks this, on a blocking lane, before reclaiming a
    /// directory as residue of a failed attempt.
    ///
    /// # Errors
    ///
    /// Returns the facts refusals of a member scan.
    pub fn holds_member(
        &self,
        key: &ScribeAssemblyKey,
        member: StagedMemberId,
    ) -> Result<bool, HotStageError> {
        Ok(matches!(
            scan_member(&self.member_directory(key, member))?,
            MemberScan::Complete(_)
        ))
    }

    /// Loads and validates exactly one complete member of one assembly key.
    ///
    /// Assembly reads a claim's members individually rather than rescanning the
    /// namespace, and it reads them through the same validation startup uses:
    /// a run whose footer no longer reads or names other facts stops the claim
    /// rather than reaching a published object.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::UnknownMember`] when the member is absent or
    /// incomplete, [`HotStageError::Invalid`] when it belongs to another key,
    /// and the facts refusals of a member scan.
    pub async fn member(
        &self,
        key: &ScribeAssemblyKey,
        member: StagedMemberId,
    ) -> Result<StagedMember, HotStageError> {
        let directory = self.member_directory(key, member);
        match scan_member_blocking(directory).await? {
            MemberScan::Complete(staged) if staged.key == *key && staged.member() == member => {
                Ok(staged)
            }
            MemberScan::Complete(_) => Err(HotStageError::Invalid {
                name: format!("{}-{}", member.shard(), member.generation()),
                detail: "the member's runs name another key or generation".to_owned(),
            }),
            MemberScan::Torn { .. } => Err(HotStageError::UnknownMember {
                shard: member.shard(),
                generation: member.generation(),
            }),
        }
    }

    /// Scans the whole staged namespace at startup and joins claims to runs.
    ///
    /// Per key directory: incomplete claim temporaries are removed; every
    /// claim record is read, and one that does not read stops startup; every
    /// member directory is scanned. A committed claim's surviving members have
    /// their WAL ranges folded and are removed with the record. A claim without
    /// a commit must find every member it names complete, or startup stops.
    /// Members named by no claim are Ready when complete and discarded when
    /// torn, together with every later generation of the same shard: their
    /// WAL cannot have retired, because retirement waits for a member and
    /// its predecessors to sync, so replay restores their rows.
    ///
    /// A direct claim's record names no run. Committed, or among `reconciled`
    /// (the publication identities whose durable manifests startup already
    /// committed), its WAL range is folded; otherwise it is a floor on its
    /// shard exactly like a torn member, because its rows are only in the
    /// WAL. Either way its record is removed last.
    ///
    /// Every kept member's WAL range is folded into its shard manifest before
    /// this returns, so WAL replay, which runs after it, skips the rows staged
    /// members already hold.
    ///
    /// This is a startup scan: run while a member is being staged, it would
    /// discard that member's runs before they are complete.
    ///
    /// # Errors
    ///
    /// Returns the first refusal: an unreadable or contradictory claim record,
    /// a member named by two claims, a claim naming a missing or torn member,
    /// run facts that contradict their location, or durable IO failure.
    pub async fn recover(
        &self,
        reconciled: &HashSet<String>,
    ) -> Result<HashMap<ScribeAssemblyKey, RecoveredKey>, HotStageError> {
        let mut recovered: HashMap<ScribeAssemblyKey, RecoveredKey> = HashMap::new();
        let mut keys = match tokio::fs::read_dir(&self.root).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(recovered),
            Err(error) => return Err(stage_io("open the staged namespace")(error)),
        };
        while let Some(entry) = keys
            .next_entry()
            .await
            .map_err(stage_io("read the staged namespace"))?
        {
            if !is_directory(&entry).await? {
                continue;
            }
            self.recover_key(&entry.path(), reconciled, &mut recovered)
                .await?;
        }
        Ok(recovered)
    }

    /// Recovers one key directory into `recovered`; see [`Self::recover`].
    ///
    /// # Errors
    ///
    /// Returns the refusals described on [`Self::recover`].
    async fn recover_key(
        &self,
        directory: &Path,
        reconciled: &HashSet<String>,
        recovered: &mut HashMap<ScribeAssemblyKey, RecoveredKey>,
    ) -> Result<(), HotStageError> {
        let (claims, mut scans) = read_key_directory(directory).await?;
        let owner = claim_owners(&claims)?;
        let mut retired = Vec::new();
        let mut published_direct = Vec::new();
        let mut direct_floors = Vec::new();
        let mut kept = RecoveredKey {
            ready: Vec::new(),
            claims: Vec::new(),
            pending_direct_usage: Vec::new(),
        };
        for record in claims {
            let claim = StagingClaimId::from_hex(&record.claim_id).ok_or_else(|| {
                HotStageError::Invalid {
                    name: format!("{CLAIM_RECORD_PREFIX}{}", record.claim_id),
                    detail: "the claim identity is not a 32-byte hex digest".to_owned(),
                }
            })?;
            if let Some(direct) = &record.direct {
                match self
                    .classify_direct_claim(directory, reconciled, claim, &record, direct)
                    .await?
                {
                    DirectClaimRecovery::Published { key, facts } => {
                        published_direct.push((key, facts));
                        retired.push((claim, record.members()));
                    }
                    DirectClaimRecovery::PendingUsage {
                        key,
                        facts,
                        pending,
                    } => {
                        published_direct.push((key, facts));
                        kept.pending_direct_usage.push(*pending);
                    }
                    DirectClaimRecovery::Unpublished { member } => {
                        direct_floors.push(member);
                        retired.push((claim, record.members()));
                    }
                }
                continue;
            }
            if record.commit.is_some() {
                retired.push((claim, record.members()));
                continue;
            }
            let mut members = Vec::with_capacity(record.members.len());
            for member in record.members() {
                match scans.remove(&member) {
                    Some((_, MemberScan::Complete(staged))) => members.push(staged),
                    _ => {
                        return Err(HotStageError::MissingMember {
                            claim: record.claim_id.clone(),
                            shard: member.shard(),
                            generation: member.generation(),
                        });
                    }
                }
            }
            kept.claims.push(RecoveredClaim { claim, members });
        }
        let (retiring, discarded) = partition_member_scans(scans, &owner, direct_floors, &mut kept);
        let key = self.key_of(directory, &kept)?;
        if let Some(key) = &key {
            // The fold below lets replay skip the kept members' rows, so their
            // entries must be durable first.
            fsync_directory(directory).await?;
            self.sync_key_entry(key).await?;
        }
        let survivors = kept
            .ready
            .iter()
            .chain(kept.claims.iter().flat_map(|claim| &claim.members))
            .map(|member| (&member.key, &member.facts));
        self.fold_into_manifests(
            survivors.chain(
                retiring
                    .iter()
                    .chain(&published_direct)
                    .map(|(key, facts)| (key, facts)),
            ),
        )
        .await?;
        let mut removed = false;
        for (_, path) in discarded {
            removed |= remove_directory(&path).await?;
        }
        if removed {
            fsync_directory(directory).await?;
        }
        for (claim, _) in retired {
            remove_file(&directory.join(claim_record_name(claim))).await?;
        }
        if let Some(key) = key {
            recovered.insert(key, kept);
        }
        Ok(())
    }

    /// Classifies one persisted direct-claim record during key recovery and
    /// persists `usage_pending` before returning when a reconciled claim still
    /// owes usage emission.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Invalid`] when the direct claim names another
    /// key directory, or any IO refusal while persisting `usage_pending`.
    async fn classify_direct_claim(
        &self,
        directory: &Path,
        reconciled: &HashSet<String>,
        claim: StagingClaimId,
        record: &ClaimRecord,
        direct: &DirectMember,
    ) -> Result<DirectClaimRecovery, HotStageError> {
        let name = claim_record_name(claim);
        let direct_key = direct.facts.assembly_key(&name)?;
        if self.key_directory(&direct_key) != directory {
            return Err(HotStageError::Invalid {
                name,
                detail: "the direct claim names another key".to_owned(),
            });
        }
        if record.commit.is_some() {
            return Ok(DirectClaimRecovery::Published {
                key: direct_key,
                facts: direct.facts.clone(),
            });
        }
        if record.usage_pending
            || reconciled.contains(
                &crate::scribe::persistence::ScribeStageMover::publication_identity(
                    &direct.object_base,
                ),
            )
        {
            if let Some(usage) = direct.facts.usage().filter(|u| !u.is_empty()) {
                if !record.usage_pending {
                    self.mark_direct_usage_pending(&direct_key, claim, direct)
                        .await?;
                }
                return Ok(DirectClaimRecovery::PendingUsage {
                    key: direct_key.clone(),
                    facts: direct.facts.clone(),
                    pending: Box::new(PendingDirectUsage {
                        key: direct_key,
                        claim,
                        direct: direct.clone(),
                        usage: usage.clone(),
                    }),
                });
            }
            return Ok(DirectClaimRecovery::Published {
                key: direct_key,
                facts: direct.facts.clone(),
            });
        }
        Ok(DirectClaimRecovery::Unpublished {
            member: direct.facts.member(),
        })
    }

    /// Returns the one key every kept member of a directory belongs to.
    ///
    /// # Errors
    ///
    /// Returns [`HotStageError::Invalid`] when kept members name different
    /// keys or a key whose digest is not the directory's name.
    fn key_of(
        &self,
        directory: &Path,
        kept: &RecoveredKey,
    ) -> Result<Option<ScribeAssemblyKey>, HotStageError> {
        let mut keys = kept
            .ready
            .iter()
            .chain(kept.claims.iter().flat_map(|claim| &claim.members))
            .map(|member| &member.key)
            .chain(kept.pending_direct_usage.iter().map(|pending| &pending.key));
        let Some(first) = keys.next() else {
            return Ok(None);
        };
        if keys.any(|key| key != first) || self.key_directory(first) != directory {
            return Err(HotStageError::Invalid {
                name: directory
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                detail: "staged members contradict their key directory".to_owned(),
            });
        }
        Ok(Some(first.clone()))
    }
}

impl MemberScan {
    /// Returns the facts any readable run named, complete or not.
    fn facts(self) -> Option<(ScribeAssemblyKey, StagedMemberFacts)> {
        match self {
            Self::Complete(member) => Some((member.key, member.facts)),
            Self::Torn { facts } => facts,
        }
    }
}

/// Every member directory a staged key directory holds, scanned, keyed by
/// member: its path and what the scan found.
type MemberScans = HashMap<StagedMemberId, (PathBuf, MemberScan)>;

/// A key directory's member scans once sorted: the facts claimed members
/// retire, and the member directories to discard in removal order.
type SortedMemberScans = (
    Vec<(ScribeAssemblyKey, StagedMemberFacts)>,
    Vec<(StagedMemberId, PathBuf)>,
);

/// Reads one staged key directory: its claim records and a scan of every
/// member directory, removing pending member directories and temporary claim
/// files as it goes.
///
/// # Errors
///
/// Returns [`HotStageError::Io`] when the directory cannot be read or a
/// leftover cannot be removed, and [`HotStageError::Invalid`] when it holds a
/// file the staging layout does not name or a member directory or claim record
/// that does not parse.
async fn read_key_directory(
    directory: &Path,
) -> Result<(Vec<ClaimRecord>, MemberScans), HotStageError> {
    let mut claims = Vec::new();
    let mut scans = HashMap::new();
    let mut entries = tokio::fs::read_dir(directory)
        .await
        .map_err(stage_io("open a staged key directory"))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(stage_io("read a staged key directory"))?
    {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_directory(&entry).await? {
            if name.ends_with(PENDING_MEMBER_SUFFIX) {
                remove_directory(&path).await?;
                continue;
            }
            let member = parse_member_directory(&name)?;
            scans.insert(member, (path.clone(), scan_member_blocking(path).await?));
        } else if name.ends_with(CLAIM_TEMPORARY_SUFFIX) {
            remove_file(&path).await?;
        } else if name.starts_with(CLAIM_RECORD_PREFIX) && name.ends_with(CLAIM_RECORD_SUFFIX) {
            claims.push(read_claim_record(&path).await?);
        } else {
            return Err(HotStageError::Invalid {
                name,
                detail: "the staged key directory holds an unknown file".to_owned(),
            });
        }
    }
    Ok((claims, scans))
}

/// Maps every member a claim names to the one claim naming it.
///
/// # Errors
///
/// Returns [`HotStageError::Invalid`] when two claims name the same member.
fn claim_owners(claims: &[ClaimRecord]) -> Result<HashMap<StagedMemberId, String>, HotStageError> {
    let mut owner = HashMap::new();
    for record in claims {
        for member in record.members() {
            if owner.insert(member, record.claim_id.clone()).is_some() {
                return Err(HotStageError::Invalid {
                    name: format!("{CLAIM_RECORD_PREFIX}{}", record.claim_id),
                    detail: format!(
                        "member {}-{} is named by two claims",
                        member.shard(),
                        member.generation()
                    ),
                });
            }
        }
    }
    Ok(owner)
}

/// Sorts a key directory's member scans into kept, retiring, and discarded
/// members.
///
/// Unclaimed complete members are kept in `kept.ready` unless they sit
/// behind a torn member or a direct claim's floor on their shard; claimed
/// members retire their facts. The returned discarded members are ordered
/// latest generation first, the order they must be removed in.
fn partition_member_scans(
    scans: MemberScans,
    owner: &HashMap<StagedMemberId, String>,
    direct_floors: Vec<StagedMemberId>,
    kept: &mut RecoveredKey,
) -> SortedMemberScans {
    // A generation encodes while its predecessor still stages and only
    // registers once that predecessor did, so a complete member can sit
    // behind a torn one on its shard. Neither registered, so the WAL still
    // holds both; keeping the later one would fold a watermark past the
    // torn one's rows and replay would skip them.
    let mut torn_floor: HashMap<u16, u64> = HashMap::new();
    let torn = scans
        .iter()
        .filter(|(member, (_, scan))| {
            !owner.contains_key(*member) && matches!(scan, MemberScan::Torn { .. })
        })
        .map(|(member, _)| *member);
    for member in torn.chain(direct_floors) {
        let floor = torn_floor.entry(member.shard()).or_insert(u64::MAX);
        *floor = (*floor).min(member.generation());
    }
    let behind_torn = |member: &StagedMemberId| {
        torn_floor
            .get(&member.shard())
            .is_some_and(|floor| member.generation() > *floor)
    };
    let mut retiring = Vec::new();
    let mut discarded = Vec::new();
    for (member, (path, scan)) in scans {
        match (owner.contains_key(&member), scan) {
            (false, MemberScan::Complete(_)) if behind_torn(&member) => {
                discarded.push((member, path));
            }
            (false, MemberScan::Complete(staged)) => kept.ready.push(staged),
            (false, MemberScan::Torn { .. }) => discarded.push((member, path)),
            (true, scan) => {
                retiring.extend(scan.facts());
                discarded.push((member, path));
            }
        }
    }
    // Latest generation first: a crash partway through must never leave a
    // later member without the torn floor that discarded it.
    discarded.sort_unstable_by_key(|(member, _)| {
        std::cmp::Reverse((member.shard(), member.generation()))
    });
    (retiring, discarded)
}

/// Scans one member directory off the async runtime.
///
/// # Errors
///
/// Returns the refusals of [`scan_member`].
async fn scan_member_blocking(directory: PathBuf) -> Result<MemberScan, HotStageError> {
    tokio::task::spawn_blocking(move || scan_member(&directory))
        .await
        .map_err(|error| HotStageError::Io {
            operation: "scan a staged member",
            detail: error.to_string(),
        })?
}

/// Reads every run of one member directory and decides whether it is complete.
///
/// A run whose footer does not read is torn. Every readable run must carry the
/// same facts, naming this directory's member, and a run's body must decode;
/// together the runs must hold exactly the member's rows, and fewer means a
/// run is missing. An absent directory is torn with no facts.
///
/// # Errors
///
/// Returns [`HotStageError::Invalid`], [`HotStageError::Malformed`], or
/// [`HotStageError::UnknownVersion`] when readable runs carry contradictory
/// or unreadable facts, more rows than their member, or an undecodable body,
/// and [`HotStageError::Io`] when the directory cannot be listed.
fn scan_member(directory: &Path) -> Result<MemberScan, HotStageError> {
    let mut paths = match std::fs::read_dir(directory) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(stage_io("list a staged member directory"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MemberScan::Torn { facts: None });
        }
        Err(error) => return Err(stage_io("open a staged member directory")(error)),
    };
    paths.sort();
    let name = directory
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut facts: Option<StagedMemberFacts> = None;
    let mut footers = Vec::with_capacity(paths.len());
    let mut torn = paths.is_empty();
    let mut encoded_bytes = 0_u64;
    let mut rows = 0_u64;
    for path in &paths {
        let Ok(sealed) = crate::vortex::SealedRun::open_recovered(path) else {
            torn = true;
            continue;
        };
        let run_facts = StagedMemberFacts::from_seal(&name, sealed.seal())?;
        match &facts {
            Some(existing) if *existing != run_facts => {
                return Err(HotStageError::Invalid {
                    name,
                    detail: "the member's runs carry different facts".to_owned(),
                });
            }
            Some(_) => {}
            None => facts = Some(run_facts),
        }
        let footer = RunFooter {
            footer: sealed.footer().clone(),
            schema: Arc::clone(sealed.seal().schema()),
        };
        rows = rows.saturating_add(footer.footer.row_count());
        preflight(&name, sealed)?;
        encoded_bytes = encoded_bytes.saturating_add(
            std::fs::metadata(path)
                .map_err(stage_io("stat a staged run"))?
                .len(),
        );
        footers.push(footer);
    }
    let Some(facts) = facts else {
        return Ok(MemberScan::Torn { facts: None });
    };
    let key = facts.assembly_key(&name)?;
    if name != format!("{}-{}", facts.shard, facts.generation) {
        return Err(HotStageError::Invalid {
            name,
            detail: "the runs name another member than their directory".to_owned(),
        });
    }
    if rows > facts.rows {
        return Err(HotStageError::Invalid {
            name,
            detail: format!("the runs hold {rows} rows of a {}-row member", facts.rows),
        });
    }
    if torn || rows < facts.rows {
        return Ok(MemberScan::Torn {
            facts: Some((key, facts)),
        });
    }
    Ok(MemberScan::Complete(StagedMember {
        key,
        facts,
        runs: paths,
        footers,
        encoded_bytes,
    }))
}

/// Proves one run's body decodes, bounded to one small batch.
///
/// # Errors
///
/// Returns [`HotStageError::Invalid`] when decoding fails or yields no rows.
fn preflight(name: &str, sealed: crate::vortex::SealedRun) -> Result<(), HotStageError> {
    let invalid = |detail: String| HotStageError::Invalid {
        name: name.to_owned(),
        detail,
    };
    let batch = sealed
        .into_batches(None, PREFLIGHT_BATCH_ROWS)
        .map_err(|error| invalid(format!("start the staged run preflight: {error}")))?
        .next()
        .transpose()
        .map_err(|error| invalid(format!("decode the staged run preflight: {error}")))?;
    match batch {
        Some(batch) if batch.num_rows() > 0 => Ok(()),
        _ => Err(invalid("the staged run decoded no rows".to_owned())),
    }
}

/// Parses a member directory name, `<shard>-<generation>`.
///
/// # Errors
///
/// Returns [`HotStageError::Invalid`] for any other name.
fn parse_member_directory(name: &str) -> Result<StagedMemberId, HotStageError> {
    name.split_once('-')
        .and_then(|(shard, generation)| {
            Some(StagedMemberId::new(
                shard.parse().ok()?,
                generation.parse().ok()?,
            ))
        })
        .ok_or_else(|| HotStageError::Invalid {
            name: name.to_owned(),
            detail: "the staged key directory holds an unknown directory".to_owned(),
        })
}

/// Returns a claim record's file name.
fn claim_record_name(claim: StagingClaimId) -> String {
    format!("{CLAIM_RECORD_PREFIX}{claim}{CLAIM_RECORD_SUFFIX}")
}

/// Reads and decodes one claim record.
///
/// # Errors
///
/// Returns [`HotStageError::Io`] when the file cannot be read,
/// [`HotStageError::Malformed`] when it exceeds the bound or does not decode,
/// and [`HotStageError::UnknownVersion`] for another version.
async fn read_claim_record(path: &Path) -> Result<ClaimRecord, HotStageError> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(stage_io("stat a staging claim record"))?;
    if metadata.len() > MAX_CLAIM_RECORD_BYTES {
        return Err(HotStageError::Malformed {
            name,
            detail: format!(
                "record is {} bytes, above the {MAX_CLAIM_RECORD_BYTES}-byte bound",
                metadata.len()
            ),
        });
    }
    let bytes = tokio::fs::read(path)
        .await
        .map_err(stage_io("read a staging claim record"))?;
    let record: ClaimRecord =
        serde_json::from_slice(&bytes).map_err(|error| HotStageError::Malformed {
            name: name.clone(),
            detail: error.to_string(),
        })?;
    if record.version != CLAIM_RECORD_VERSION {
        return Err(HotStageError::UnknownVersion {
            name,
            found: record.version,
            expected: CLAIM_RECORD_VERSION,
        });
    }
    Ok(record)
}

/// Reports whether a directory entry is itself a directory.
///
/// # Errors
///
/// Returns [`HotStageError::Io`] when the entry cannot be typed.
async fn is_directory(entry: &tokio::fs::DirEntry) -> Result<bool, HotStageError> {
    Ok(entry
        .file_type()
        .await
        .map_err(stage_io("type a staged entry"))?
        .is_dir())
}

/// Removes one file, accepting restart-idempotent absence.
///
/// # Errors
///
/// Returns [`HotStageError::Io`] for removal failures other than absence.
async fn remove_file(path: &Path) -> Result<(), HotStageError> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(stage_io("remove a staged file")(error)),
    }
}

/// Removes one member directory, returning whether anything was removed.
///
/// # Errors
///
/// Returns [`HotStageError::Io`] for removal failures other than absence.
async fn remove_directory(path: &Path) -> Result<bool, HotStageError> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(stage_io("remove a staged member directory")(error)),
    }
}

/// Counter of every fsync the staged namespace issues, files and
/// directories alike, so the durable cost of a member's lifecycle is
/// observable per claim.
const STAGE_FSYNCS_TOTAL: &str = "bifrost_scribe_stage_fsyncs_total";

/// Fsyncs one file's contents and counts it in [`STAGE_FSYNCS_TOTAL`].
///
/// # Errors
///
/// Returns [`HotStageError::Io`] when the file cannot be opened or synced.
async fn fsync_file(path: &Path) -> Result<(), HotStageError> {
    tokio::fs::File::open(path)
        .await
        .map_err(stage_io("open a staged file for fsync"))?
        .sync_all()
        .await
        .map_err(stage_io("fsync a staged file"))?;
    metrics::counter!(STAGE_FSYNCS_TOTAL).increment(1);
    Ok(())
}

/// Fsyncs one directory so a rename or removal inside it is durable, and
/// counts it in [`STAGE_FSYNCS_TOTAL`].
///
/// # Errors
///
/// Returns [`HotStageError::Io`] when the directory cannot be opened or synced.
async fn fsync_directory(path: &Path) -> Result<(), HotStageError> {
    tokio::fs::File::open(path)
        .await
        .map_err(stage_io("open a staged directory for fsync"))?
        .sync_all()
        .await
        .map_err(stage_io("fsync a staged directory"))?;
    metrics::counter!(STAGE_FSYNCS_TOTAL).increment(1);
    Ok(())
}

/// Renders bytes as lowercase hex for durable facts and path components.
fn hex(bytes: &[u8; 32]) -> String {
    use std::fmt::Write as _;

    let mut rendered = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(rendered, "{byte:02x}");
    }
    rendered
}

/// Parses a lowercase 32-byte hex digest written by [`hex`].
fn unhex(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 {
        return None;
    }
    let mut bytes = [0_u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        let start = index * 2;
        *byte = u8::from_str_radix(value.get(start..start + 2)?, 16).ok()?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::TenantTableBinding;
    use crate::scribe::member_stager::{
        ScribeMemberStager, StageMemberRequest, StagedMemberOrigin, tests::frozen_member,
    };

    /// Stages one complete 64-row member of `tenant`'s fixture table at
    /// `shard`/`generation`, returning its key and identity.
    ///
    /// # Panics
    ///
    /// Panics when the member cannot encode or become durable.
    async fn stage_member(
        stage: &Arc<ScribeHotStage>,
        tenant: DataTenantId,
        shard: u16,
        generation: u64,
    ) -> (ScribeAssemblyKey, StagedMemberId) {
        let frozen = frozen_member(tenant, 64);
        let binding = TenantTableBinding::resolve((tenant, frozen.seal_key.table.clone()))
            .expect("tenant binding");
        let layout = crate::tables::hourly_test_layout(frozen.schema.as_ref());
        let stager = ScribeMemberStager::new(Arc::clone(stage));
        let wal = generation * 10;
        let staged = stager
            .encode_runs(StageMemberRequest {
                frozen: &frozen,
                binding: &binding,
                layout: &layout,
                origin: StagedMemberOrigin {
                    node_id: NodeId::new(Uuid::from_u128(0x5eed)),
                    writer_epoch: WriterEpoch::new(3),
                    shard,
                    generation,
                    wal: StagedLsnRange {
                        min: wal,
                        max: wal + 9,
                    },
                },
                memory: crate::resources::ScribeResources::for_test(),
                ready_at: Utc::now(),
            })
            .expect("the member encodes");
        let key = staged.key().clone();
        let member = staged.member();
        stager
            .publish_ready(staged)
            .await
            .expect("the member becomes durable");
        (key, member)
    }

    /// Tears one member the way a crash before its runs synced can: its first
    /// run loses its tail, and with it the footer.
    ///
    /// # Panics
    ///
    /// Panics when the member directory cannot be listed or truncated.
    fn tear(stage: &ScribeHotStage, key: &ScribeAssemblyKey, member: StagedMemberId) {
        let mut runs: Vec<_> = std::fs::read_dir(stage.member_directory(key, member))
            .expect("member directory lists")
            .map(|entry| entry.expect("member entry").path())
            .collect();
        runs.sort();
        let run = std::fs::OpenOptions::new()
            .write(true)
            .open(&runs[0])
            .expect("run opens");
        let length = run.metadata().expect("run stats").len();
        run.set_len(length / 2).expect("run truncates");
    }

    /// Returns a fixed claim identity for record fixtures.
    fn claim() -> StagingClaimId {
        StagingClaimId::from_hex(&"ab".repeat(32)).expect("a 32-byte hex identity")
    }

    /// A torn member is discarded at recovery, and so is every later
    /// generation of its shard and key, while other shards keep theirs.
    ///
    /// The later generation is complete, but it could only have registered
    /// after the torn one, so the WAL still holds both; keeping it would fold
    /// a watermark past the torn member's rows and replay would skip them.
    ///
    /// # Panics
    ///
    /// Panics when staging or recovery fails, or recovery keeps a member
    /// behind a torn one or drops one on another shard.
    #[tokio::test]
    async fn a_torn_member_is_discarded_with_every_later_generation_of_its_shard() {
        let root = tempfile::tempdir().expect("staging root");
        let stage = Arc::new(ScribeHotStage::new(root.path().join("stage")));
        let tenant = DataTenantId::new_v7();
        let (key, torn) = stage_member(&stage, tenant, 1, 1).await;
        let (_, later) = stage_member(&stage, tenant, 1, 2).await;
        let (_, other_shard) = stage_member(&stage, tenant, 2, 1).await;
        tear(&stage, &key, torn);

        let recovered = stage
            .recover(&HashSet::new())
            .await
            .expect("recovery discards torn members");
        let kept = &recovered[&key];
        assert_eq!(
            kept.ready
                .iter()
                .map(StagedMember::member)
                .collect::<Vec<_>>(),
            vec![other_shard],
            "only the other shard's member survives"
        );
        for member in [torn, later] {
            assert!(!stage.member_directory(&key, member).exists());
        }
    }

    /// A claim without a commit recovers under its original identity with
    /// every member it names, and none of them is offered as ready.
    ///
    /// # Panics
    ///
    /// Panics when staging, formation, or recovery fails, or the claim
    /// recovers with another identity or membership.
    #[tokio::test]
    async fn a_claim_without_a_commit_recovers_as_itself() {
        let root = tempfile::tempdir().expect("staging root");
        let stage = Arc::new(ScribeHotStage::new(root.path().join("stage")));
        let tenant = DataTenantId::new_v7();
        let (key, first) = stage_member(&stage, tenant, 1, 1).await;
        let (_, second) = stage_member(&stage, tenant, 1, 2).await;
        stage
            .form_claim(&key, claim(), &[first, second], None)
            .await
            .expect("the claim forms");

        let recovered = stage
            .recover(&HashSet::new())
            .await
            .expect("recovery joins the claim");
        let kept = &recovered[&key];
        assert!(kept.ready.is_empty(), "claimed members are not ready");
        assert_eq!(kept.claims.len(), 1);
        assert_eq!(kept.claims[0].claim, claim());
        assert_eq!(
            kept.claims[0]
                .members
                .iter()
                .map(StagedMember::member)
                .collect::<Vec<_>>(),
            vec![first, second]
        );
    }

    /// An uncommitted direct claim is a floor on its shard: a later complete
    /// generation behind it is discarded so replay restores both, while a
    /// direct claim whose publication startup reconciled folds its WAL range.
    /// Either way its record is removed.
    ///
    /// # Panics
    ///
    /// Panics when staging, formation, or recovery fails, recovery keeps a
    /// member behind an unpublished direct claim, a reconciled one leaves its
    /// WAL range unfolded, or a retry with other durable facts re-forms.
    #[tokio::test]
    async fn a_direct_claim_recovers_as_a_floor_until_its_publication_reconciles() {
        let tenant = DataTenantId::new_v7();
        let root = tempfile::tempdir().expect("staging root");
        let wal_root = root.path().join("wal");
        let stage = Arc::new(
            ScribeHotStage::new(root.path().join("stage")).with_wal_root(wal_root.clone()),
        );
        let (key, later) = stage_member(&stage, tenant, 1, 2).await;
        let direct = DirectMember {
            facts: StagedMemberFacts::new(
                &key,
                StagedMemberId::new(1, 1),
                StagedLsnRange { min: 10, max: 19 },
                64,
                1,
                Utc::now(),
            ),
            object_base: "objects/direct".to_owned(),
        };
        let record = stage.key_directory(&key).join(claim_record_name(claim()));
        let manifest = crate::scribe::replay::shard_manifest_path(
            &wal_root,
            StreamIdentity::new(key.node_id(), key.writer_epoch()),
            1,
        );
        let stream_dir = manifest
            .parent()
            .and_then(Path::parent)
            .expect("the manifest sits under its stream");
        std::fs::create_dir_all(stream_dir).expect("the WAL stream directory exists");
        let sealed = || {
            crate::scribe::manifest::read_manifest(&manifest)
                .expect("the manifest reads")
                .and_then(|manifest| manifest.get_sealed_lsn(&key.seal_key()))
        };

        stage
            .form_claim(&key, claim(), &[], Some(&direct))
            .await
            .expect("the direct claim forms");
        let recovered = stage
            .recover(&HashSet::new())
            .await
            .expect("recovery settles the direct claim");
        assert!(
            !recovered.contains_key(&key),
            "nothing behind the floor is kept"
        );
        assert!(!stage.member_directory(&key, later).exists());
        assert!(!record.exists(), "the settled record is removed");
        assert_eq!(sealed(), None, "an unpublished direct claim folds nothing");

        stage
            .form_claim(&key, claim(), &[], Some(&direct))
            .await
            .expect("the direct claim forms again");
        let retry = |wal_max| DirectMember {
            facts: StagedMemberFacts::new(
                &key,
                StagedMemberId::new(1, 1),
                StagedLsnRange {
                    min: 10,
                    max: wal_max,
                },
                64,
                1,
                Utc::now(),
            ),
            object_base: direct.object_base.clone(),
        };
        stage
            .form_claim(&key, claim(), &[], Some(&retry(19)))
            .await
            .expect("a retry differing only in its ready instant re-forms");
        assert!(
            matches!(
                stage.form_claim(&key, claim(), &[], Some(&retry(29))).await,
                Err(HotStageError::Invalid { .. })
            ),
            "a retry naming another WAL range is refused"
        );
        let reconciled = HashSet::from([
            crate::scribe::persistence::ScribeStageMover::publication_identity(&direct.object_base),
        ]);
        stage
            .recover(&reconciled)
            .await
            .expect("recovery settles the reconciled claim");
        assert!(!record.exists(), "the settled record is removed");
        assert_eq!(
            sealed(),
            Some(crate::scribe::wal::WalLsn::new(19)),
            "a reconciled direct claim folds its WAL range"
        );
    }

    /// A reconciled direct claim carrying metered usage folds its WAL floor to
    /// suppress duplicate data replay while retaining its claim record on disk
    /// (`usage_pending = true`) across repeated restarts until explicitly
    /// retired after usage acknowledgement.
    ///
    /// # Panics
    ///
    /// Panics if pending usage is dropped on first or second restart, if the
    /// WAL floor is unfolded, or if retirement leaves the record behind.
    #[tokio::test]
    async fn reconciled_direct_claim_with_usage_survives_restarts_until_acknowledged() {
        use wyrd_spec::usage::{USAGE_METER_VERSION, UsageSource};

        let tenant = DataTenantId::new_v7();
        let root = tempfile::tempdir().expect("staging root");
        let wal_root = root.path().join("wal");
        let stage = Arc::new(
            ScribeHotStage::new(root.path().join("stage")).with_wal_root(wal_root.clone()),
        );
        let (key, other) = stage_member(&stage, tenant, 1, 2).await;
        // Remove the helper staged member so ONLY the direct claim (WAL 10..=19)
        // exists under `key` and can advance the shard manifest to LSN 19.
        std::fs::remove_dir_all(stage.member_directory(&key, other))
            .expect("remove helper staged member");
        let summary = crate::usage::UsageSummary {
            meter_version: USAGE_METER_VERSION,
            entries: vec![crate::usage::UsageEntry {
                accepted_at_micros: 1_764_000_000_000_000,
                source: UsageSource::CustomData,
                bytes: 512,
                rows: 4,
                objects: 0,
            }],
        };
        let direct = DirectMember {
            facts: StagedMemberFacts::new(
                &key,
                StagedMemberId::new(1, 1),
                StagedLsnRange { min: 10, max: 19 },
                64,
                4,
                Utc::now(),
            )
            .with_usage(Some(summary.clone())),
            object_base: "objects/direct-usage".to_owned(),
        };
        let record_path = stage.key_directory(&key).join(claim_record_name(claim()));
        let manifest = crate::scribe::replay::shard_manifest_path(
            &wal_root,
            StreamIdentity::new(key.node_id(), key.writer_epoch()),
            1,
        );
        std::fs::create_dir_all(
            manifest
                .parent()
                .and_then(Path::parent)
                .expect("stream dir"),
        )
        .expect("create WAL stream dir");

        stage
            .form_claim(&key, claim(), &[], Some(&direct))
            .await
            .expect("direct claim forms");

        // Restart 1: publication manifest reconciled -> WAL floor folds, claim
        // record stays durable with `usage_pending = true`, pending usage returned.
        let reconciled = HashSet::from([
            crate::scribe::persistence::ScribeStageMover::publication_identity(&direct.object_base),
        ]);
        let r1 = stage
            .recover(&reconciled)
            .await
            .expect("first recovery preserves pending usage");
        assert!(record_path.exists(), "claim record stays durable until ack");
        let pending_r1 = &r1.get(&key).expect("key kept").pending_direct_usage;
        assert_eq!(pending_r1.len(), 1);
        assert_eq!(pending_r1[0].usage, summary);
        let sealed = crate::scribe::manifest::read_manifest(&manifest)
            .expect("manifest reads")
            .and_then(|m| m.get_sealed_lsn(&key.seal_key()));
        assert_eq!(sealed, Some(crate::scribe::wal::WalLsn::new(19)));

        // Restart 2 (publication manifest already cleaned up -> empty `reconciled`):
        // claim record still carries `usage_pending = true`, so pending usage is
        // recovered with the identical deterministic delivery identity.
        let r2 = stage
            .recover(&HashSet::new())
            .await
            .expect("second recovery preserves pending usage without publication manifest");
        assert!(
            record_path.exists(),
            "claim record still durable across restart 2"
        );
        let pending_r2 = &r2
            .get(&key)
            .expect("key kept on restart 2")
            .pending_direct_usage;
        assert_eq!(pending_r2.len(), 1);
        assert_eq!(pending_r2[0].claim, pending_r1[0].claim);
        assert_eq!(pending_r2[0].usage, summary);

        // After emitter acknowledgement, retiring the claim removes the record.
        stage
            .retire_claim(&key, claim(), &[direct.facts.member()], Some(&direct))
            .await
            .expect("retire after usage ack");
        assert!(
            !record_path.exists(),
            "claim record removed after usage ack"
        );
        let r3 = stage
            .recover(&HashSet::new())
            .await
            .expect("third recovery sees settled claim");
        assert!(
            r3.get(&key)
                .is_none_or(|k| k.pending_direct_usage.is_empty()),
            "retired claim must not emit again"
        );
    }

    /// Recovery stops on a claim that names a torn member and on a claim
    /// record it cannot read, rather than publishing fewer rows than the
    /// claim owns or guessing its membership.
    ///
    /// # Panics
    ///
    /// Panics when recovery accepts either state.
    #[tokio::test]
    async fn recovery_fails_closed_on_a_torn_claim_member_or_an_unreadable_claim() {
        let root = tempfile::tempdir().expect("staging root");
        let stage = Arc::new(ScribeHotStage::new(root.path().join("stage")));
        let tenant = DataTenantId::new_v7();
        let (key, member) = stage_member(&stage, tenant, 1, 1).await;
        stage
            .form_claim(&key, claim(), &[member], None)
            .await
            .expect("the claim forms");
        let record = stage.key_directory(&key).join(claim_record_name(claim()));
        let formed = std::fs::read(&record).expect("the claim record reads");

        std::fs::write(&record, b"{").expect("the record is overwritten");
        assert!(matches!(
            stage.recover(&HashSet::new()).await,
            Err(HotStageError::Malformed { .. })
        ));

        std::fs::write(&record, formed).expect("the record is restored");
        tear(&stage, &key, member);
        assert!(matches!(
            stage.recover(&HashSet::new()).await,
            Err(HotStageError::MissingMember { .. })
        ));
    }

    /// A member's run, its directory and its key directory sync in one batch,
    /// with the root added for the first member of a key; a claim record costs
    /// two at formation and two at commit; retirement syncs nothing, and its
    /// record, even across a retried retirement, goes only after the key
    /// directory's next sync.
    ///
    /// # Panics
    ///
    /// Panics when a step fails or issues a different number of syncs.
    #[tokio::test(flavor = "current_thread")]
    async fn a_claim_syncs_its_record_only_at_formation_and_commit() {
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let syncs = || {
            recorder
                .snapshot()
                .counters
                .get(STAGE_FSYNCS_TOTAL)
                .copied()
                .unwrap_or(0)
        };
        let root = tempfile::tempdir().expect("staging root");
        let stage = Arc::new(ScribeHotStage::new(root.path().join("stage")));
        let tenant = DataTenantId::new_v7();
        let before = syncs();
        let (key, first) = stage_member(&stage, tenant, 1, 1).await;
        let first_cost = syncs() - before;
        let before = syncs();
        let (_, second) = stage_member(&stage, tenant, 1, 2).await;
        assert_eq!(
            (first_cost, syncs() - before),
            (4, 3),
            "the run and both directories sync per member, the root once per key"
        );
        let members = [first, second];

        let before = syncs();
        stage
            .form_claim(&key, claim(), &members, None)
            .await
            .expect("the claim forms");
        assert_eq!(
            syncs() - before,
            2,
            "formation syncs the record and its directory"
        );
        let before = syncs();
        stage
            .commit_claim(
                &key,
                claim(),
                &members,
                None,
                ClaimCommit {
                    file_list_commit_key: "node:10:29".to_owned(),
                    published_object_identities: vec!["hot-0.parquet".to_owned()],
                },
            )
            .await
            .expect("the commit records");
        assert_eq!(
            syncs() - before,
            2,
            "the commit syncs the record and its directory"
        );
        let before = syncs();
        stage
            .retire_claim(&key, claim(), &members, None)
            .await
            .expect("the claim retires");
        assert_eq!(syncs() - before, 0, "retirement issues no fsync");
        let record = stage.key_directory(&key).join(claim_record_name(claim()));
        assert!(
            record.exists(),
            "the record outlives the removal until the key directory syncs"
        );
        stage
            .retire_claim(&key, claim(), &members, None)
            .await
            .expect("a retried retirement succeeds");
        assert!(
            record.exists(),
            "a retry keeps the record until the removal is durable"
        );

        let (_, third) = stage_member(&stage, tenant, 1, 3).await;
        assert!(
            !record.exists(),
            "the next key-directory sync unlinks the retired record"
        );
        let recovered = stage
            .recover(&HashSet::new())
            .await
            .expect("recovery rescans");
        let ready: Vec<_> = recovered
            .values()
            .flat_map(|key| &key.ready)
            .map(|member| member.facts.member())
            .collect();
        assert_eq!(ready, vec![third], "only the unclaimed member is recovered");
    }
}
