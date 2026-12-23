//! Canonical pod-local Scribe shard routing.

use blake3::Hasher;
use wyrd_spec::ids::DataTenantId;

use crate::catalog::TableRef;

/// Lane count test WAL framing helpers use to stamp segment shard ids.
///
/// Production routes with the running shard count; replay maps any recorded
/// id onto that count, so a helper's lane only needs to be a valid id.
#[cfg(any(test, feature = "test-support"))]
pub const TEST_SHARD_COUNT: usize = 16;

/// Routes one tenant/table to its owning shard lane among `shard_count`.
///
/// Every batch of one tenant/table lands on one shard, so one key's memtable
/// is never split across shards and a busy table flushes on its own triggers
/// rather than spreading writable data over every lane. A client retry of the
/// same batch returns to the same lane, which holds its in-memory
/// (`synced_not_inserted`) and WAL dedup state, because its key does.
///
/// Correctness is gateway-independent: the fenced-publication `AppendSliceId`
/// uniqueness check is the sole authoritative cross-pod exactly-once mechanism.
/// Scribe storage identities (`node_id`, `writer_epoch`, `shard_id`) prevent
/// cross-pod publication collisions without any gateway routing contract.
///
/// The input bytes hashed are:
/// 1. Authenticated tenant UUID bytes.
/// 2. Canonical table FQN bytes. No caller may hash an unverified table string.
///
/// The lane is the little-endian first eight digest bytes modulo
/// `shard_count`. A lane is recomputed, never stored, so a count change only
/// moves future batches; replay maps each record's recorded shard onto the
/// running count.
///
/// # Panics
///
/// Panics when `shard_count` is zero; [`crate::scribe::geometry::ScribeGeometry`]
/// refuses a zero count before any shard exists.
#[must_use]
pub fn shard_for(tenant: DataTenantId, table: &TableRef, shard_count: usize) -> usize {
    let mut hasher = Hasher::new();
    hasher.update(tenant.as_uuid().as_bytes());
    hasher.update(table.fqn().as_bytes());
    let digest = hasher.finalize();
    let prefix = u64::from_le_bytes(
        digest.as_bytes()[..8]
            .try_into()
            .expect("a blake3 digest is longer than eight bytes"),
    );
    let lanes = u64::try_from(shard_count).expect("a shard count fits in u64");
    usize::try_from(prefix % lanes).expect("a lane below the shard count fits in usize")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::namespaces::BifrostNamespace;

    /// Routing is an equality function of `(tenant, canonical table)` inside
    /// the configured topology, every component of the key moves the lane,
    /// and distinct tables can reach every lane of a sixteen-lane pod.
    ///
    /// # Panics
    ///
    /// Panics when a lane leaves the topology, changes for the same key,
    /// ignores a key component, or when some lane is unreachable.
    #[test]
    fn scribe_routing_is_a_key_function_that_reaches_every_lane() {
        /// Lane count the reachability clause is proven against.
        const LANES: usize = 16;
        let tenant = DataTenantId::new(
            uuid::Uuid::parse_str("0192f000-0000-7000-8000-00000000a1a1")
                .expect("fixed UUID is valid"),
        )
        .expect("fixed tenant UUID is a valid DataTenantId");
        let table = TableRef::new(BifrostNamespace::Bifrost, "events");

        let route = shard_for(tenant, &table, LANES);
        assert!(
            route < LANES,
            "routing must stay inside the topology, got {route}"
        );
        assert_eq!(
            shard_for(tenant, &table, LANES),
            route,
            "routing must be a pure equality function of its key"
        );

        // Each component feeds the key: varying it alone moves some lane.
        let tables = |namespace| {
            (0..64).map(move |ordinal| TableRef::new(namespace, format!("events_{ordinal}")))
        };
        let other_tenant = DataTenantId::new_v7();
        assert!(
            tables(BifrostNamespace::Bifrost)
                .any(|table| shard_for(tenant, &table, LANES)
                    != shard_for(other_tenant, &table, LANES)),
            "the tenant must feed the routing key"
        );
        assert!(
            tables(BifrostNamespace::Bifrost)
                .zip(tables(BifrostNamespace::Audit))
                .any(|(table, twin)| shard_for(tenant, &table, LANES)
                    != shard_for(tenant, &twin, LANES)),
            "the namespace must feed the routing key"
        );

        let mut reached = [false; LANES];
        for table in tables(BifrostNamespace::Bifrost).chain(tables(BifrostNamespace::Datasets)) {
            reached[shard_for(tenant, &table, LANES)] = true;
        }
        let unreached: Vec<usize> = (0..LANES).filter(|lane| !reached[*lane]).collect();
        assert!(
            unreached.is_empty(),
            "distinct tables must be able to reach all sixteen lanes; unreached: {unreached:?}"
        );
    }
}
